mod copy;
mod wrapped_url;
mod double_click;
mod local_image;
mod output_wakeup;
mod refresh;
mod sizing_controls;
mod desktop_controls {
    pub(super) const OSC: &[u8] = b"\x1b]7779;";
    pub(super) const SELECT_TEXT: &[u8] = b"\x1b]7779;select-text\x07";
    pub(super) const TEXT_READY: &[u8] = b"\x1b]7779;text-ready\x07";
}
mod status_commands;
mod word;
use ruwac_protocol::{MAX_TEXT, request, write_frame};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    io::{self, Read, Write},
    os::unix::net::UnixStream,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
static STOP: AtomicBool = AtomicBool::new(false);
/// The next live frame starts from a cleared screen (first frame, resize).
static CLEAR: AtomicBool = AtomicBool::new(true);
extern "C" fn signal(_: i32) {
    STOP.store(true, Ordering::Relaxed);
}
#[derive(Debug, PartialEq)]
pub enum Input {
    Keyboard(Vec<u8>),
    Mouse(Vec<u8>),
    Paste(Vec<u8>),
    /// The outer terminal's OSC 52 answer with the desktop mouse selection.
    Selection(String),
    SizingMenu,
    SelectText,
    PrimaryPending,
    PrimaryReply(String),
    Rejected(&'static str),
}
#[derive(Default)]
pub struct Decoder {
    buf: Vec<u8>,
    paste: Option<Vec<u8>>,
    discard_paste: bool,
    discard_desktop_message: bool,
}
impl Decoder {
    pub fn feed(&mut self, b: &[u8]) -> Vec<Input> {
        self.buf.extend_from_slice(b);
        let mut out = Vec::new();
        loop {
            if self.discard_desktop_message {
                if let Some(end) = self.buf.iter().position(|byte| *byte == 7 || *byte == 27) {
                    // A new escape starts its own input sequence.
                    let count = end + usize::from(self.buf[end] == 7);
                    self.buf.drain(..count);
                    self.discard_desktop_message = false;
                } else {
                    self.buf.clear();
                    break;
                }
            }
            if self.paste.is_some() {
                if let Some(i) = find(&self.buf, b"\x1b[201~") {
                    let mut p = self.paste.take().unwrap();
                    if !self.discard_paste {
                        p.extend_from_slice(&self.buf[..i]);
                    }
                    self.buf.drain(..i + 6);
                    if self.discard_paste {
                        self.discard_paste = false;
                        continue;
                    }
                    if p.len() > MAX_TEXT {
                        out.push(Input::Rejected("paste exceeds 256 KiB"))
                    } else {
                        out.push(Input::Paste(p))
                    }
                    continue;
                }
                let n = self.buf.len().saturating_sub(5);
                if self.discard_paste {
                    self.buf.drain(..n);
                    break;
                }
                if self.paste.as_ref().unwrap().len() + n > MAX_TEXT {
                    self.paste = Some(Vec::new());
                    self.discard_paste = true;
                    self.buf.drain(..n);
                    out.push(Input::Rejected("paste exceeds 256 KiB"));
                    break;
                }
                self.paste.as_mut().unwrap().extend(self.buf.drain(..n));
                break;
            }
            if self.buf.is_empty() {
                break;
            }
            if self.buf.starts_with(b"\x1b[200~") {
                self.buf.drain(..6);
                self.paste = Some(Vec::new());
                continue;
            }
            if self.buf[0] != 27 {
                let n = self
                    .buf
                    .iter()
                    .position(|b| *b == 27)
                    .unwrap_or(self.buf.len());
                let b = &self.buf[..n];
                let valid = match std::str::from_utf8(b) {
                    Ok(_) => n,
                    Err(e) if e.error_len().is_none() => e.valid_up_to(),
                    Err(_) => {
                        self.buf.drain(..n);
                        out.push(Input::Rejected("input is not UTF-8"));
                        continue;
                    }
                };
                if valid == 0 {
                    break;
                }
                out.push(Input::Keyboard(self.buf.drain(..valid).collect()));
                continue;
            }
            if self.buf.len() == 1 {
                break;
            }
            if self.buf[1] == b'[' {
                if self.buf.len() < 3 {
                    break;
                }
                let end = self.buf[2..]
                    .iter()
                    .position(|b| (0x40..=0x7e).contains(b))
                    .map(|n| n + 3);
                let Some(mut n) = end else {
                    if self.buf.len() > 4096 {
                        out.push(Input::Keyboard(self.buf.drain(..).collect()));
                    }
                    break;
                };
                if self.buf[2] == b'M' {
                    if self.buf.len() < 6 {
                        break;
                    }
                    n = 6;
                }
                let b: Vec<_> = self.buf.drain(..n).collect();
                let mouse = b.starts_with(b"\x1b[<") && matches!(b.last(), Some(b'M' | b'm'))
                    || b.starts_with(b"\x1b[M");
                let cap = b.last() == Some(&b'c')
                    && (b.starts_with(b"\x1b[?") || b.starts_with(b"\x1b[>"))
                    && b[3..b.len() - 1]
                        .iter()
                        .all(|x| x.is_ascii_digit() || *x == b';');
                if mouse {
                    out.push(Input::Mouse(b))
                } else if !cap {
                    out.push(Input::Keyboard(b))
                }
                continue;
            }
            if self.buf[1] == b'O' {
                if self.buf.len() < 3 {
                    break;
                }
                out.push(Input::Keyboard(self.buf.drain(..3).collect()));
                continue;
            }
            if self.buf.starts_with(desktop_controls::OSC) {
                let start = desktop_controls::OSC.len();
                if let Some(end) = self.buf[start..]
                    .iter()
                    .position(|byte| *byte == 7 || *byte == 27)
                    .map(|end| start + end)
                {
                    let n = end + usize::from(self.buf[end] == 7);
                    match &self.buf[..n] {
                        sizing_controls::OPEN => out.push(Input::SizingMenu),
                        desktop_controls::SELECT_TEXT => out.push(Input::SelectText),
                        _ => {}
                    }
                    self.buf.drain(..n);
                    continue;
                }
                if self.buf.len() >= sizing_controls::OPEN.len().max(desktop_controls::SELECT_TEXT.len()) {
                    self.buf.clear();
                    self.discard_desktop_message = true;
                }
                break;
            }
            if self.buf[1] == b']' {
                let end = self
                    .buf
                    .iter()
                    .position(|b| *b == 7)
                    .map(|i| i + 1)
                    .or_else(|| find(&self.buf, b"\x1b\\").map(|i| i + 2));
                // A selection answer carries up to 128 KiB as base64.
                let limit = if self.buf.starts_with(b"\x1b]52;") {
                    SELECTION_LIMIT * 4 / 3 + 64
                } else {
                    4096
                };
                let Some(n) = end else {
                    if self.buf.len() > limit {
                        out.push(Input::Keyboard(self.buf.drain(..).collect()));
                    }
                    break;
                };
                let b: Vec<_> = self.buf.drain(..n).collect();
                let cap = (b.starts_with(b"\x1b]10;rgb:") || b.starts_with(b"\x1b]11;rgb:"))
                    && b.iter().all(|x| x.is_ascii());
                let private_primary = b.starts_with(b"\x1b]52;r;");
                if let Some(data) = b
                    .strip_prefix(b"\x1b]52;p;")
                    .or_else(|| b.strip_prefix(b"\x1b]52;r;"))
                {
                    let data = data
                        .strip_suffix(b"\x07")
                        .or_else(|| data.strip_suffix(b"\x1b\\"))
                        .unwrap_or(data);
                    if private_primary && data == b"!" {
                        out.push(Input::PrimaryPending);
                    } else if let Some(text) = base64_decode(data)
                        .and_then(|t| String::from_utf8(t).ok())
                        .filter(|t| t.len() <= SELECTION_LIMIT && !t.contains('\0'))
                    {
                        out.push(if private_primary {
                            Input::PrimaryReply(text)
                        } else {
                            Input::Selection(text)
                        });
                    }
                } else if !cap {
                    out.push(Input::Keyboard(b))
                }
                continue;
            }
            out.push(Input::Keyboard(self.buf.drain(..2).collect()));
        }
        out
    }
    pub fn escape_timeout(&mut self) -> Vec<Input> {
        if self.paste.is_none() && self.buf == [27] {
            self.buf.clear();
            vec![Input::Keyboard(vec![27])]
        } else {
            vec![]
        }
    }
}
/// Mouse selections exchanged with the outer terminal over OSC 52 PRIMARY.
const SELECTION_LIMIT: usize = 128 * 1024;
const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
fn base64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
        for i in 0..4 {
            out.push(if i <= chunk.len() {
                BASE64[(n >> (18 - 6 * i) & 63) as usize] as char
            } else {
                '='
            });
        }
    }
    out
}
fn base64_decode(data: &[u8]) -> Option<Vec<u8>> {
    let data = data
        .strip_suffix(b"==")
        .or_else(|| data.strip_suffix(b"="))
        .unwrap_or(data);
    let mut out = Vec::with_capacity(data.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0);
    for c in data {
        acc = acc << 6 | BASE64.iter().position(|b| b == c)? as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum PrimaryPhase {
    Negotiating,
    WaitingForDesktop,
    Legacy,
}

struct PendingPrimary {
    pane: String,
    phase: PrimaryPhase,
    deadline: Instant,
}

fn request_primary(legacy: bool) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    stdout.write_all(if legacy {
        b"\x1b]52;p;?\x07"
    } else {
        b"\x1b]52;r;?\x07"
    })?;
    stdout.flush()
}

/// Offer a mouse selection to the outer terminal's desktop PRIMARY (OSC 52);
/// terminals without OSC 52 ignore it and the session buffer still has it.
fn offer_selection(text: &str) {
    if text.is_empty() || text.len() > SELECTION_LIMIT {
        return;
    }
    let mut stdout = io::stdout().lock();
    let _ = write!(stdout, "\x1b]52;p;{}\x07", base64_encode(text.as_bytes()));
    let _ = stdout.flush();
}
/// Seed relay state from a frame: offers that already exist are history.
fn clipboard_offers(frame: &Value) -> HashMap<String, u64> {
    frame["panes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| Some((p["id"].as_str()?.to_owned(), p["clipboard_offer"].as_u64()?)))
        .collect()
}
/// A program in the active pane wrote OSC 52 CLIPBOARD right after the user's
/// own input in this client (e.g. Claude Code copying a selection). Pass it
/// on to the outer terminal, which applies its own gesture policy. Engines
/// without CLIPBOARD offers (before 0.4.83) never report one.
fn relay_clipboard(
    s: &mut Connection,
    frame: &Value,
    seen: &mut HashMap<String, u64>,
    gesture: bool,
) {
    let current = clipboard_offers(frame);
    let active = frame["active_pane"].as_str().unwrap_or("");
    let fresh = current
        .get(active)
        .copied()
        .filter(|serial| seen.get(active).is_none_or(|old| serial > old));
    seen.extend(current);
    let Some(serial) = fresh.filter(|_| gesture) else {
        return;
    };
    if let Ok(reply) = call(s, "pane.clipboard", json!({"pane":active,"serial":serial})) {
        if let Some(text) = reply["text"].as_str() {
            offer_clipboard(text);
        }
    }
}
fn offer_clipboard(text: &str) {
    if text.is_empty() || text.len() > SELECTION_LIMIT {
        return;
    }
    let mut stdout = io::stdout().lock();
    let _ = write!(stdout, "\x1b]52;c;{}\x07", base64_encode(text.as_bytes()));
    let _ = stdout.flush();
}
fn find(b: &[u8], needle: &[u8]) -> Option<usize> {
    b.windows(needle.len()).position(|x| x == needle)
}
struct Raw {
    term: libc::termios,
    term_handler: libc::sighandler_t,
    int_handler: libc::sighandler_t,
    alternate_screen: bool,
}
impl Raw {
    fn enter(alternate_screen: bool) -> io::Result<Self> {
        unsafe {
            if libc::isatty(0) != 1 || libc::isatty(1) != 1 {
                return Err(io::Error::other("attach requires a terminal"));
            }
            let mut old = std::mem::zeroed();
            if libc::tcgetattr(0, &mut old) != 0 {
                return Err(io::Error::last_os_error());
            }
            let mut raw = old;
            libc::cfmakeraw(&mut raw);
            if libc::tcsetattr(0, libc::TCSANOW, &raw) != 0 {
                return Err(io::Error::last_os_error());
            }
            let th = libc::signal(libc::SIGTERM, signal as *const () as libc::sighandler_t);
            let ih = libc::signal(libc::SIGINT, signal as *const () as libc::sighandler_t);
            let guard = Self {
                term: old,
                term_handler: th,
                int_handler: ih,
                alternate_screen,
            };
            let mut stdout = io::stdout().lock();
            stdout.write_all(b"\x1b[22;0t")?;
            if alternate_screen {
                stdout.write_all(b"\x1b[?1049h")?;
            }
            stdout.write_all(b"\x1b[?2004h\x1b[?25l")?;
            stdout.flush()?;
            Ok(guard)
        }
    }
}
impl Drop for Raw {
    fn drop(&mut self) {
        let mut stdout = io::stdout().lock();
        let _ = stdout.write_all(b"\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1004l\x1b[?2004l\x1b[?25h\x1b[0m");
        if self.alternate_screen {
            let _ = stdout.write_all(b"\x1b[?1049l");
        }
        let _ = stdout.write_all(b"\x1b[23;0t");
        let _ = stdout.flush();
        unsafe {
            libc::tcsetattr(0, libc::TCSANOW, &self.term);
            libc::signal(libc::SIGTERM, self.term_handler);
            libc::signal(libc::SIGINT, self.int_handler);
        }
    }
}
fn terminal_dimensions() -> (u16, u16) {
    unsafe {
        let mut s: libc::winsize = std::mem::zeroed();
        if libc::ioctl(0, libc::TIOCGWINSZ, &mut s) != 0 {
            return (24, 80);
        }
        (
            if s.ws_row == 0 { 24 } else { s.ws_row },
            if s.ws_col == 0 { 80 } else { s.ws_col },
        )
    }
}
fn dimensions(limits: ruwac_protocol::TerminalLimits) -> (u16, u16) {
    let (rows, cols) = terminal_dimensions();
    limits.clamp(rows.saturating_sub(1), cols)
}

struct Connection {
    stream: UnixStream,
    sizing_lease: Option<String>,
    viewport: Option<(u16, u16)>,
    render_links: bool,
    styled_history: bool,
}
impl Connection {
    fn new(stream: UnixStream) -> Self {
        Self {
            stream,
            sizing_lease: None,
            viewport: None,
            render_links: false,
            styled_history: false,
        }
    }
}
impl std::ops::Deref for Connection {
    type Target = UnixStream;
    fn deref(&self) -> &UnixStream {
        &self.stream
    }
}
impl std::ops::DerefMut for Connection {
    fn deref_mut(&mut self) -> &mut UnixStream {
        &mut self.stream
    }
}
fn raw_call(c: &mut Connection, m: &str, v: Value) -> io::Result<Value> {
    let s = &mut c.stream;
    let sent = request(m, v);
    write_frame(s, &sent)?;
    s.set_read_timeout(Some(Duration::from_secs(if m == "client.render" {
        15
    } else {
        5
    })))?;
    let mut r = ruwac_protocol::read_frame_with_limit(
        s,
        if m == "client.render" {
            ruwac_protocol::MAX_RENDER_FRAME
        } else {
            ruwac_protocol::MAX_FRAME
        },
    )?;
    if r["version"] != 0 || r["id"] != sent.id {
        return Err(io::Error::other("Protocol/correlation rejected"));
    }
    if let Some(e) = r.get("error") {
        return Err(io::Error::other(e.to_string()));
    }
    Ok(r["result"].take())
}
fn call(s: &mut Connection, m: &str, mut v: Value) -> io::Result<Value> {
    if m == "client.render" && s.render_links {
        v["links"] = json!(true);
    }
    if matches!(m, "session.create" | "window.create" | "pane.create") && v.get("argv").is_none() {
        v["argv"] = json!(ruwac_pty::shell::default_terminal_argv().map_err(io::Error::other)?);
    }
    if matches!(m, "session.attach" | "client.resize") {
        s.viewport = v["rows"]
            .as_u64()
            .zip(v["cols"].as_u64())
            .map(|(r, c)| (r as u16, c as u16));
    }
    if m == "session.attach" {
        s.sizing_lease = None;
    }
    if matches!(
        m,
        "client.resize"
            | "window.create"
            | "pane.create"
            | "pane.close"
            | "pane.layout"
            | "session.sizeRelease"
    ) {
        if let Some(token) = &s.sizing_lease {
            v["size_generation"] = json!(token);
        }
    }
    let retry_viewport = v.clone();
    let result = ruwac_protocol::client_call(m, v, |m, v| raw_call(s, m, v));
    let mut result = match result {
        Err(error)
            if m == "client.resize"
                && serde_json::from_str::<Value>(&error.to_string())
                    .is_ok_and(|e| e["code"] == "SIZE_NOT_OWNED") =>
        {
            // A revoked controller becomes a viewer. Only allocation is safe
            // to repeat; input and structural changes are never replayed.
            s.sizing_lease = None;
            let mut params = retry_viewport;
            params.as_object_mut().unwrap().remove("size_generation");
            raw_call(s, m, params)?
        }
        other => other?,
    };
    if m == "session.sizeClaim" {
        s.sizing_lease = result["generation"].as_str().map(str::to_owned);
    }
    if matches!(m, "session.detach" | "session.sizeRelease")
        || (m == "client.render" && result["size_role"] == "viewer")
    {
        s.sizing_lease = None;
    }
    if m == "client.render" && result["unchanged"] != true && result.get("session_name").is_none() {
        if let Ok(sessions) = call(s, "session.list", json!({})) {
            if let Some(session) = sessions
                .as_array()
                .and_then(|rows| rows.iter().find(|row| row["id"] == result["session"]))
            {
                result["session_name"] = session["name"].clone();
                result["rows"] = session["rows"].clone();
                result["cols"] = session["cols"].clone();
            }
        }
        if let Ok(windows) = call(s, "window.list", json!({"session":result["session"]})) {
            if let Some(rows) = windows.as_array() {
                result["window_index"] =
                    json!(rows.iter().position(|row| row["id"] == result["window"]));
                result["windows"] = json!(
                    rows.iter()
                        .enumerate()
                        .map(
                            |(index, row)| json!({"id":row["id"],"index":index,"name":row["name"]})
                        )
                        .collect::<Vec<_>>()
                );
            }
        }
    }
    Ok(result)
}
fn sgr(c: &Value, fg: bool) -> String {
    let base = if fg { 38 } else { 48 };
    if let Some(a) = c.as_array() {
        format!("{base};2;{};{};{}", a[0], a[1], a[2])
    } else {
        let n = c.as_u64().unwrap_or(256);
        if n < 8 {
            format!("{}", if fg { 30 } else { 40 } + n)
        } else if n < 16 {
            format!("{}", if fg { 90 } else { 100 } + n - 8)
        } else if n < 256 {
            format!("{base};5;{n}")
        } else if n >= 259 && n <= 266 {
            format!("{base};5;{}", n - 259)
        } else {
            if fg { "39" } else { "49" }.into()
        }
    }
}
fn safe(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect()
}
fn window_identity(v: &Value) -> String {
    format!(
        "{} · {}:{}",
        elide(&safe(v["session_name"].as_str().unwrap_or("session")), 48),
        v["window_index"].as_u64().unwrap_or(0),
        elide(
            &safe(&status_commands::name(v, &v["window"], &v["name"])),
            96
        )
    )
}
struct StatusLayout {
    text: String,
    hits: Vec<(usize, usize, String)>,
}
fn elide(text: &str, columns: usize) -> String {
    if copy::width(text) <= columns {
        text.into()
    } else if columns == 0 {
        String::new()
    } else {
        format!("{}…", copy::clip(text, columns - 1))
    }
}
fn status_layout(v: &Value, size: (u16, u16), status: &str) -> StatusLayout {
    let columns = size.1 as usize;
    let rows = v["windows"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let shared = if v["rows"].as_u64().unwrap_or(size.0 as u64) != size.0 as u64
        || v["cols"].as_u64().unwrap_or(size.1 as u64) != size.1 as u64
    {
        format!(
            " · shared PTY {}×{}; view {}×{}",
            v["cols"], v["rows"], size.1, size.0
        )
    } else {
        String::new()
    };
    let identity = window_identity(v);
    let prefix_limit = if rows.is_empty() {
        columns
    } else {
        (columns * 2 / 3).min(columns.saturating_sub(10))
    };
    let role = if v["size_role"] == "viewer" {
        format!(
            "Viewer {}×{}{} · ",
            v["cols"],
            v["rows"],
            if v["rows"].as_u64().unwrap_or(0) > size.0 as u64
                || v["cols"].as_u64().unwrap_or(0) > size.1 as u64
            {
                " cropped"
            } else {
                ""
            }
        )
    } else if v["size_role"] == "size_controller" {
        // This connection holds the sizing lease of a controller-owned session.
        format!("Controller {}×{} · ", v["cols"], v["rows"])
    } else {
        String::new()
    };
    let prefix = if status.trim().is_empty() {
        format!("{role}RUWAC {identity}{shared}")
    } else {
        // Preserve the actual notice before spending the remaining prefix
        // space on identity; the dedicated window list still shows selection.
        let notice = elide(&safe(status), prefix_limit.saturating_sub(15));
        let identity = elide(
            &identity,
            prefix_limit.saturating_sub(9 + copy::width(&notice)),
        );
        format!("{role}RUWAC {identity} · {notice}{shared}")
    };
    let prefix = elide(&prefix, prefix_limit);
    let mut layout = StatusLayout {
        text: prefix,
        hits: Vec::new(),
    };
    if rows.is_empty() || columns.saturating_sub(copy::width(&layout.text)) < 4 {
        return layout;
    }
    layout.text.push_str(" · ");
    let base = copy::width(&layout.text);
    let available = columns.saturating_sub(base);
    let cap = (available / rows.len().min(4)).max(1);
    let active = rows
        .iter()
        .position(|r| r["id"] == v["window"])
        .unwrap_or(0);
    let labels: Vec<_> = rows
        .iter()
        .map(|r| {
            let selected = r["id"] == v["window"];
            let raw = format!(
                "{}:{}",
                r["index"].as_u64().unwrap_or(0),
                safe(&status_commands::name(v, &r["id"], &r["name"]))
            );
            format!(
                "{}{}",
                elide(&raw, cap.saturating_sub(usize::from(selected))),
                if selected { "*" } else { "" }
            )
        })
        .collect();
    let span = |start: usize, end: usize| {
        labels[start..=end]
            .iter()
            .map(|l| copy::width(l))
            .sum::<usize>()
            + end
            - start
    };
    let mut start = 0;
    if span(0, rows.len() - 1) > available {
        start = active;
        while start > 0
            && span(start - 1, active)
                + usize::from(start > 1) * 2
                + usize::from(active + 1 < rows.len()) * 2
                <= available
        {
            start -= 1;
        }
    }
    let mut used = 0;
    if start > 0 {
        layout.text.push_str("‹ ");
        if let Some(id) = rows[start - 1]["id"].as_str() {
            layout.hits.push((base, base + 2, id.into()));
        }
        used = 2;
    }
    let mut i = start;
    while i < rows.len() {
        let space = usize::from(i > start);
        let reserve = usize::from(i + 1 < rows.len()) * 2;
        let room = available.saturating_sub(used + space + reserve);
        if room == 0 {
            break;
        }
        if space > 0 {
            layout.text.push(' ');
            used += 1;
        }
        let label = elide(&labels[i], room);
        let width = copy::width(&label);
        if let Some(id) = rows[i]["id"].as_str() {
            layout
                .hits
                .push((base + used, base + used + width, id.into()));
        }
        layout.text.push_str(&label);
        used += width;
        i += 1;
    }
    if i < rows.len() && used + 2 <= available {
        layout.text.push_str(" ›");
        if let Some(id) = rows[i]["id"].as_str() {
            layout.hits.push((base + used, base + used + 2, id.into()));
        }
    }
    layout
}
fn status_line(v: &Value, size: (u16, u16), status: &str) -> String {
    status_layout(v, size, status).text
}
fn status_window_at(v: &Value, size: (u16, u16), status: &str, column: usize) -> Option<String> {
    status_layout(v, size, status)
        .hits
        .into_iter()
        .find_map(|(left, right, id)| (left <= column && column < right).then_some(id))
}
fn status_mouse(
    v: &Value,
    bytes: &[u8],
    screen: (u16, u16),
    status: &str,
) -> (bool, Option<String>) {
    let Some(text) = std::str::from_utf8(bytes)
        .ok()
        .and_then(|s| s.strip_prefix("\x1b[<"))
    else {
        return (false, None);
    };
    let Some(last) = text
        .as_bytes()
        .last()
        .copied()
        .filter(|b| matches!(b, b'M' | b'm'))
    else {
        return (false, None);
    };
    let parts: Vec<_> = text[..text.len() - 1]
        .split(';')
        .map(str::parse::<usize>)
        .collect();
    let [Ok(button), Ok(x), Ok(y)] = parts.as_slice() else {
        return (false, None);
    };
    if *y != screen.0 as usize {
        return (false, None);
    }
    let target = if last == b'M' && *button == 0 && *x > 0 {
        status_window_at(v, (screen.0.saturating_sub(1), screen.1), status, x - 1)
    } else {
        None
    };
    (true, target)
}

// Draw only reserved cells. Older daemons have adjacent pane rectangles;
// their application content must never be overwritten by a decorative line.
fn divider_cells(v: &Value) -> std::collections::BTreeMap<(u64, u64), u8> {
    let mut out = std::collections::BTreeMap::new();
    let Some(panes) = v["panes"].as_array() else {
        return out;
    };
    let rects: Vec<_> = panes
        .iter()
        .map(|p| {
            let r = &p["rect"];
            (
                r["x"].as_u64().unwrap_or(0),
                r["y"].as_u64().unwrap_or(0),
                r["cols"].as_u64().unwrap_or(0).min(1024),
                r["rows"].as_u64().unwrap_or(0).min(512),
            )
        })
        .collect();
    let empty = |x, y| {
        !rects
            .iter()
            .any(|&(a, b, w, h)| a <= x && x < a + w && b <= y && y < b + h)
    };
    for &(x, y, w, h) in &rects {
        if x > 0 {
            for row in y..y + h {
                if empty(x - 1, row) {
                    *out.entry((row, x - 1)).or_insert(0) |= 1;
                }
            }
        }
        if y > 0 {
            for col in x..x + w {
                if empty(col, y - 1) {
                    *out.entry((y - 1, col)).or_insert(0) |= 2;
                }
            }
        }
    }
    out
}
/// Two render frames show the same content (revision numbers aside).
fn same_frame(a: &Value, b: &Value) -> bool {
    let (Some(a), Some(b)) = (a.as_object(), b.as_object()) else {
        return false;
    };
    a.len() == b.len()
        && a.iter()
            .all(|(k, v)| k == "revision" || b.get(k).is_some_and(|w| w == v))
}
/// Acknowledge a new daemon revision even when another session caused it.
/// Otherwise every later poll asks for the same full, unchanged view again.
fn accept_render_frame(snapshot: &mut Value, mut fresh: Value) -> bool {
    if fresh["unchanged"] == true {
        if let Some(revision) = fresh["revision"].as_u64() {
            if snapshot["revision"].as_u64().is_none_or(|old| revision >= old) {
                snapshot["revision"] = json!(revision);
            }
        }
        return false;
    }
    // Client-only status metadata must not turn every daemon poll into a full
    // redraw, especially when RUWAC clients are nested inside one another.
    if let (Some(commands), Some(object)) = (snapshot.get("_commands"), fresh.as_object_mut()) {
        object.insert("_commands".into(), commands.clone());
    }
    let changed = !same_frame(&fresh, snapshot);
    *snapshot = fresh;
    changed
}
fn observe_running_window(frame: &Value, observed: &mut HashSet<String>) {
    if let Some(windows) = frame["windows"].as_array() {
        observed.retain(|id| {
            windows
                .iter()
                .any(|w| w["id"].as_str() == Some(id.as_str()))
        });
    }
    if frame["panes"]
        .as_array()
        .is_some_and(|panes| panes.iter().any(|p| p["ended"] != true))
    {
        if let Some(window) = frame["window"].as_str() {
            observed.insert(window.into());
        }
    }
}
/// Window index for Alt+0…9 (ESC followed by a digit).
fn alt_digit(key: &copy::Key) -> Option<usize> {
    match key {
        copy::Key::Sequence(s) => s
            .strip_prefix('\x1b')
            .filter(|d| d.len() == 1)
            .and_then(|d| d.chars().next())
            .and_then(|c| c.to_digit(10))
            .map(|d| d as usize),
        _ => None,
    }
}
fn mouse_wanted(v: &Value) -> bool {
    mouse_request(v).is_some()
}
/// The outer terminal's mouse mode: the program's own (clicks 1000, drags
/// 1002, all motion 1003), or drags for the client's scrollback and selection.
fn mouse_request(v: &Value) -> Option<u16> {
    let p = v["panes"]
        .as_array()?
        .iter()
        .find(|p| p["id"] == v["active_pane"])?;
    let g = &p["grid"];
    if g["mouse"] != true {
        // The client scrolls history and selects for programs without mouse
        // support; Shift keeps the outer terminal's own selection.
        Some(1002)
    } else if g["mouse_motion"] == true {
        Some(1003)
    } else if g["mouse_drag"] == true {
        Some(1002)
    } else {
        Some(1000)
    }
}
/// Bind a live display cell to its UTF-8 position before reading canonical history.
fn mouse_word_source(
    snapshot: &Value,
    pane: &str,
    row: usize,
    col: usize,
) -> Option<(String, usize)> {
    let grid = &snapshot["panes"]
        .as_array()?
        .iter()
        .find(|p| p["id"] == pane)?["grid"];
    let cells = grid["cells"].as_array()?.get(row)?.as_array()?;
    cells.get(col)?;
    let mut first = col;
    while first > 0 && cells[first][1] == true {
        first -= 1;
    }
    let mut text = String::new();
    let mut byte = None;
    for (n, cell) in cells.iter().enumerate() {
        if cell[1] == true {
            continue;
        }
        if n == first {
            byte = Some(text.len());
        }
        text.push_str(cell[0].as_str()?);
    }
    Some((text, byte?))
}
/// (button, column, row, release) from an SGR mouse report; 1-based.
fn sgr_mouse(bytes: &[u8]) -> Option<(u64, u64, u64, bool)> {
    let text = std::str::from_utf8(bytes).ok()?.strip_prefix("\x1b[<")?;
    let release = text.ends_with('m');
    if !release && !text.ends_with('M') {
        return None;
    }
    let mut parts = text[..text.len() - 1].split(';').map(str::parse::<u64>);
    Some((
        parts.next()?.ok()?,
        parts.next()?.ok()?,
        parts.next()?.ok()?,
        release,
    ))
}
/// An SGR mouse report from the outer terminal mapped to the pane under the
/// pointer: (pane, structured event in pane coordinates, pane wants mouse).
fn route_mouse(v: &Value, bytes: &[u8]) -> Option<(String, Value, bool)> {
    let (button, x, y, release) = sgr_mouse(bytes)?;
    let (col, row) = (x.checked_sub(1)?, y.checked_sub(1)?);
    v["panes"].as_array()?.iter().find_map(|p| {
        let r = &p["rect"];
        let (px, py) = (r["x"].as_u64()?, r["y"].as_u64()?);
        let (w, h) = (r["cols"].as_u64()?, r["rows"].as_u64()?);
        (px <= col && col < px + w && py <= row && row < py + h).then(|| {
            (
                p["id"].as_str().unwrap_or("").to_owned(),
                json!({"button":button,"x":col - px + 1,"y":row - py + 1,"release":release}),
                p["grid"]["mouse"] == true,
            )
        })
    })
}
const STATUS_STYLE: &str = "\x1b[0;38;2;16;32;48;48;2;152;198;232m";

/// Shared live/copy SGR: selection reverses colours without discarding attributes.
fn cell_style(cell: &Value, selected: bool) -> String {
    let st = format!(
        "0;{};{};{};{}",
        sgr(&cell[2], true),
        sgr(&cell[3], false),
        if cell[4] == true { 1 } else { 22 },
        if (cell[5] == true) != selected { 7 } else { 27 }
    );
    let mut st = st;
    let extra = &cell[6];
    if extra["italic"] == true {
        st.push_str(";3");
    }
    if extra["dim"] == true {
        st.push_str(";2");
    }
    if extra["hidden"] == true {
        st.push_str(";8");
    }
    if extra["strike"] == true {
        st.push_str(";9");
    }
    match extra["underline"].as_str() {
        Some("single") => st.push_str(";4"),
        Some("double") => st.push_str(";4:2"),
        Some("curly") => st.push_str(";4:3"),
        Some("dotted") => st.push_str(";4:4"),
        Some("dashed") => st.push_str(";4:5"),
        _ => (),
    }
    if let Some(rgb) = extra["underline_color"].as_array() {
        st.push_str(&format!(";58;2;{};{};{}", rgb[0], rgb[1], rgb[2]));
    } else if let Some(index) = extra["underline_color"].as_u64().filter(|i| *i <= 255) {
        st.push_str(&format!(";58;5;{index}"));
    }
    st
}
#[derive(Default)]
struct DrawCache {
    geometry: Option<Value>,
    rows: std::collections::HashMap<String, Vec<(Value, Vec<RowLink>)>>,
    title: String,
    status: String,
    mouse: Option<u16>,
    cursor: Option<(u64, u64)>,
}
impl DrawCache {
    fn clear(&mut self) {
        self.geometry = None;
        self.rows.clear();
    }
    fn begin(&mut self, frame: &Value, screen: (u16, u16), cleared: bool) -> bool {
        let panes: Vec<_> = frame["panes"].as_array().into_iter().flatten()
            .map(|p| json!({"id":p["id"],"rect":p["rect"],"rows":p["grid"]["rows"],"cols":p["grid"]["cols"]})).collect();
        let geometry = json!({"session":frame["session"],"window":frame["window"],"screen":screen,"panes":panes});
        let full = cleared || self.geometry.as_ref() != Some(&geometry);
        if full {
            self.rows.clear();
            self.geometry = Some(geometry);
        }
        full
    }
    fn changed(&mut self, pane: &str, row: usize, cells: &Value, links: &[RowLink]) -> bool {
        let rows = self.rows.entry(pane.into()).or_default();
        if rows.get(row).is_some_and(|previous| &previous.0 == cells && previous.1 == links) {
            return false;
        }
        if rows.len() <= row {
            rows.resize_with(row + 1, Default::default);
        }
        rows[row] = (cells.clone(), links.to_vec());
        true
    }
}
#[derive(Clone, PartialEq)]
struct RowLink {
    start: u64,
    end: u64,
    uri: String,
}

fn visible_row_links(grid: &Value) -> HashMap<usize, Vec<RowLink>> {
    let mut rows: HashMap<usize, Vec<RowLink>> = HashMap::new();
    for span in grid["links"].as_array().into_iter().flatten().take(256) {
        let Some((row, start, end, uri)) = (|| {
            Some((span[0].as_u64()? as usize, span[1].as_u64()?, span[2].as_u64()?, span[3].as_str()?))
        })() else { continue };
        let scheme = uri.split_once(':').map(|(scheme, _)| scheme.to_ascii_lowercase());
        if start < end && uri.len() <= 2048
            && !uri.chars().any(|character| character.is_control() || character.is_whitespace())
            && matches!(scheme.as_deref(), Some("file" | "http" | "https"))
        {
            rows.entry(row).or_default().push(RowLink { start, end, uri: uri.to_owned() });
        }
    }
    rows
}

fn set_output_link(output: &mut String, uri: Option<&str>) {
    output.push_str("\x1b]8;;");
    output.push_str(uri.unwrap_or(""));
    output.push('\x07');
}

fn draw(v: &Value, status: &str, cache: &mut DrawCache) -> io::Result<()> {
    let cleared = CLEAR.swap(false, Ordering::Relaxed);
    let out = live_output(v, status, cache, terminal_dimensions(), cleared);
    if out.is_empty() {
        return Ok(());
    }
    let mut stdout = io::stdout().lock();
    stdout.write_all(out.as_bytes())?;
    stdout.flush()
}

fn live_output(
    v: &Value,
    status: &str,
    cache: &mut DrawCache,
    (screen_rows, screen_cols): (u16, u16),
    cleared: bool,
) -> String {
    let full = cache.begin(v, (screen_rows, screen_cols), cleared);
    let mut out = String::new();
    let title: String = window_identity(v).chars().take(160).collect();
    if full || cache.title != title {
        out.push_str(&format!("\x1b]2;RUWAC {title}\x07"));
        cache.title = title;
    }
    let mut paint = String::new();
    if cleared {
        paint.push_str("\x1b[H\x1b[2J");
    }

    // Geometry/mode changes repaint completely. Ordinary typing only replaces
    // changed rows, avoiding full-screen ANSI/SSH traffic for a single glyph.
    if full {
        let rects: Vec<_> = v["panes"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|p| {
                let r = &p["rect"];
                (
                    r["x"].as_u64().unwrap_or(0),
                    r["y"].as_u64().unwrap_or(0),
                    r["cols"]
                        .as_u64()
                        .unwrap_or(0)
                        .min(p["grid"]["cols"].as_u64().unwrap_or(0)),
                    r["rows"]
                        .as_u64()
                        .unwrap_or(0)
                        .min(p["grid"]["rows"].as_u64().unwrap_or(0)),
                )
            })
            .collect();
        for row in 0..u64::from(screen_rows.saturating_sub(1)) {
            let mut covered: Vec<_> = rects
                .iter()
                .filter(|&&(_, y, _, h)| y <= row && row < y + h)
                .map(|&(x, _, w, _)| (x.min(screen_cols as u64), (x + w).min(screen_cols as u64)))
                .collect();
            covered.sort_unstable();
            let mut right = 0;
            for (left, end) in covered {
                if left > right {
                    paint.push_str(&format!(
                        "\x1b[{};{}H\x1b[0m{}",
                        row + 1,
                        right + 1,
                        " ".repeat((left - right) as usize)
                    ));
                }
                right = right.max(end);
            }
            if right < u64::from(screen_cols) {
                paint.push_str(&format!("\x1b[{};{}H\x1b[0m\x1b[K", row + 1, right + 1));
            }
        }
    }
    let active = v["active_pane"].as_str().unwrap_or("");
    let mut cursor = None;
    if let Some(panes) = v["panes"].as_array() {
        for p in panes {
            let g = &p["grid"];
            let offset = p["rect"]["y"].as_u64().unwrap_or(0);
            let left = p["rect"]["x"].as_u64().unwrap_or(0);
            if p["id"] == active {
                let c = &g["cursor"];
                if c["visible"] == true {
                    cursor = Some((
                        offset + c["row"].as_u64().unwrap_or(0),
                        left + c["col"].as_u64().unwrap_or(0),
                    ))
                }
            }
            if let Some(rows) = g["cells"].as_array() {
                let links = visible_row_links(g);
                for (r, cells) in rows.iter().enumerate() {
                    let bottom = u64::from(screen_rows.saturating_sub(1))
                        .min(offset + p["rect"]["rows"].as_u64().unwrap_or(0));
                    let right =
                        u64::from(screen_cols).min(left + p["rect"]["cols"].as_u64().unwrap_or(0));
                    if offset + r as u64 >= bottom || left >= right {
                        break;
                    }
                    let row_links = links.get(&r).map(Vec::as_slice).unwrap_or(&[]);
                    if !cache.changed(p["id"].as_str().unwrap_or(""), r, cells, row_links) {
                        continue;
                    }
                    paint.push_str(&format!("\x1b[{};{}H", offset + r as u64 + 1, left + 1));
                    let mut style = String::new();
                    let mut active_link = None;
                    let cells = cells.as_array().unwrap();
                    for (col, cell) in cells.iter().enumerate() {
                        if left + col as u64 >= right {
                            break;
                        }
                        if cell[1] == true {
                            continue;
                        }
                        let target = row_links.iter().find(|link| link.start <= col as u64 && (col as u64) < link.end)
                            .map(|link| link.uri.as_str());
                        if target != active_link {
                            set_output_link(&mut paint, target);
                            active_link = target;
                        }
                        let st = cell_style(cell, false);
                        if st != style {
                            paint.push_str(&format!("\x1b[{st}m"));
                            style = st;
                        }
                        if left + col as u64 + 1 == right
                            && cells.get(col + 1).is_some_and(|next| next[1] == true)
                        {
                            paint.push(' ');
                        } else {
                            paint.push_str(&safe(cell[0].as_str().unwrap_or(" ")));
                        }
                    }
                    if active_link.is_some() {
                        set_output_link(&mut paint, None);
                    }
                }
            }
        }
    }
    if full {
        for ((row, col), direction) in divider_cells(v) {
            if row >= u64::from(screen_rows.saturating_sub(1)) || col >= u64::from(screen_cols) {
                continue;
            }
            let glyph = match direction {
                1 => "│",
                2 => "─",
                _ => "┼",
            };
            paint.push_str(&format!(
                "\x1b[{};{}H\x1b[0;38;2;120;170;205m{glyph}\x1b[0m",
                row + 1,
                col + 1
            ));
        }
    }
    // The daemon bounds the PTY grid, but chrome belongs to the physical
    // terminal. Keep the bar at its bottom even beyond the engine grid limits.
    let line = status_line(v, (screen_rows.saturating_sub(1), screen_cols), status);
    if full || cache.status != line {
        paint.push_str(&format!(
            "\x1b[{};1H{}{}{}\x1b[0m",
            screen_rows,
            STATUS_STYLE,
            line,
            " ".repeat((screen_cols as usize).saturating_sub(copy::width(&line)))
        ));
        cache.status = line;
    }
    // Request mouse reports only while the active program uses the mouse;
    // otherwise the outer terminal keeps native selection and middle-click
    // (touchpad three-finger tap) paste.
    let mouse = mouse_request(v);
    if full || cache.mouse != mouse {
        out.push_str(match mouse {
            Some(1003) => "\x1b[?1002l\x1b[?1000h\x1b[?1003h\x1b[?1006h",
            Some(1002) => "\x1b[?1003l\x1b[?1000h\x1b[?1002h\x1b[?1006h",
            Some(_) => "\x1b[?1002l\x1b[?1003l\x1b[?1000h\x1b[?1006h",
            None => "\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l",
        });
        cache.mouse = mouse;
    }
    if !paint.is_empty() {
        out.push_str("\x1b[?25l\x1b[0m");
        out.push_str(&paint);
        out.push_str("\x1b[0m");
    }
    let cursor = cursor.filter(|&(r, c)| {
        r < u64::from(screen_rows.saturating_sub(1)) && c < u64::from(screen_cols)
    });
    if full || !paint.is_empty() || cache.cursor != cursor {
        match cursor {
            Some((r, c)) => out.push_str(&format!("\x1b[{};{}H\x1b[?25h", r + 1, c + 1)),
            None if paint.is_empty() => out.push_str("\x1b[?25l"),
            None => (),
        }
        cache.cursor = cursor;
    }
    out
}
#[derive(Default)]
struct Config {
    prefix: u8,
    remaps: std::collections::HashMap<char, char>,
    double_prefix_previous: bool,
}
impl Config {
    fn load() -> io::Result<Self> {
        let mut c = Self {
            prefix: 1,
            ..Self::default()
        };
        if let Ok(value) = std::env::var("RUWAC_SHORTCUTS") {
            let map: std::collections::HashMap<String, String> =
                serde_json::from_str(&value).map_err(io::Error::other)?;
            if let Some(action) = map.get("double_prefix") {
                c.double_prefix_previous = match action.as_str() {
                    "literal" => false,
                    "previous" => true,
                    _ => {
                        return Err(io::Error::other(
                            "double_prefix must be literal or previous",
                        ));
                    }
                };
            }
            if let Some(prefix) = map.get("prefix") {
                let letter = prefix
                    .strip_prefix("<Control>")
                    .or_else(|| prefix.strip_prefix("Ctrl+"))
                    .or_else(|| prefix.strip_prefix("Ctrl-"))
                    .or_else(|| prefix.strip_prefix('^'));
                c.prefix = letter
                    .filter(|s| s.len() == 1 && s.as_bytes()[0].is_ascii_alphabetic())
                    .map(|s| s.as_bytes()[0].to_ascii_lowercase() & 31)
                    .ok_or_else(|| {
                        io::Error::other("TUI prefix must be Control+A through Control+Z")
                    })?;
            }
        }
        if let Ok(value) = std::env::var("RUWAC_KEYMAP") {
            let map: std::collections::HashMap<String, String> =
                serde_json::from_str(&value).map_err(io::Error::other)?;
            for (from, to) in map {
                let from = if from == "Tab" {
                    Some('\t')
                } else {
                    from.chars().next().filter(|_| from.len() == 1)
                };
                if let Some(from) = from {
                    let to = if to == "Tab" {
                        '\t'
                    } else {
                        to.chars().next().filter(|_| to.len() == 1).ok_or_else(|| {
                            io::Error::other("TUI remaps require one implemented prefix command")
                        })?
                    };
                    if !"acnpodS|\t[]\"?:z0123456789".contains(to) {
                        return Err(io::Error::other("Unsupported TUI prefix remap"));
                    }
                    c.remaps.insert(from, to);
                }
            }
        }
        Ok(c)
    }
    fn label(&self) -> String {
        format!("^{}", (self.prefix + b'@') as char)
    }
}
static ENGINE_NOTE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
/// Which engine this attachment lives in (and other engines holding the same
/// session name), shown in the status bar. Set once by the CLI before attach.
pub fn set_engine_note(note: String) {
    let _ = ENGINE_NOTE.set(note);
}
fn engine_note() -> &'static str {
    ENGINE_NOTE.get().map_or("", String::as_str)
}
/// A package update replaced this client's program on disk; it keeps running
/// the old code until it is reattached. Checked at most every five seconds.
fn update_notice() -> &'static str {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    static STALE: AtomicBool = AtomicBool::new(false);
    static CHECKED: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    if !STALE.load(Ordering::Relaxed) && now.saturating_sub(CHECKED.load(Ordering::Relaxed)) >= 5 {
        CHECKED.store(now, Ordering::Relaxed);
        STALE.store(
            replaced_on_disk(std::fs::read_link("/proc/self/exe").ok()),
            Ordering::Relaxed,
        );
    }
    if STALE.load(Ordering::Relaxed) {
        " · UPDATE INSTALLED: detach (prefix d) and reattach to load it"
    } else {
        ""
    }
}
fn replaced_on_disk(exe: Option<std::path::PathBuf>) -> bool {
    exe.is_some_and(|path| path.to_string_lossy().ends_with(" (deleted)"))
}
struct WindowRow {
    id: String,
    name: String,
}
enum Confirmation {
    ClosePanes(Vec<String>),
    Sizing(sizing_controls::Action),
}

enum Mode {
    Live,
    Copy(copy::Copy),
    Chooser {
        rows: Vec<WindowRow>,
        index: usize,
        typed: String,
    },
    Prompt(String),
    Confirm {
        action: Confirmation,
        label: String,
    },
    Help(usize),
}
fn valid_history_color(value: &Value) -> bool {
    value.is_u64()
        || value.as_array().is_some_and(|rgb| {
            rgb.len() == 3
                && rgb
                    .iter()
                    .all(|value| value.as_u64().is_some_and(|n| n <= 255))
        })
}
fn valid_history_style(value: &Value) -> bool {
    value.as_array().is_some_and(|cell| {
        cell.len() == 7
            && valid_history_color(&cell[2])
            && valid_history_color(&cell[3])
            && cell[6].is_object()
            && (cell[6]["underline_color"].is_null()
                || valid_history_color(&cell[6]["underline_color"]))
    })
}
fn history_rows(page: &Value, legacy: bool) -> io::Result<Vec<copy::Line>> {
    if legacy {
        let flags = page["wrapped"]
            .as_array()
            .filter(|a| a.len() == 1)
            .ok_or_else(|| io::Error::other("Invalid legacy history row"))?;
        let wrapped = flags[0]
            .as_bool()
            .ok_or_else(|| io::Error::other("Invalid legacy wrap flag"))?;
        let text = page["text"]
            .as_str()
            .ok_or_else(|| io::Error::other("Missing legacy text"))?;
        let text = if wrapped {
            text
        } else {
            text.strip_suffix('\n')
                .ok_or_else(|| io::Error::other("Missing history newline"))?
        };
        if text.chars().any(char::is_control) {
            return Err(io::Error::other("History row controls rejected"));
        }
        return Ok(vec![copy::Line {
            text: text.into(),
            wrapped,
            styles: Vec::new(),
        }]);
    }
    page["rows"]
        .as_array()
        .ok_or_else(|| io::Error::other("Canonical history rows unavailable"))?
        .iter()
        .map(|row| {
            let text = row["text"]
                .as_str()
                .filter(|t| !t.chars().any(char::is_control))
                .ok_or_else(|| io::Error::other("Invalid canonical row"))?;
            let wrapped = row["wrapped"]
                .as_bool()
                .ok_or_else(|| io::Error::other("Canonical wrap flag missing"))?;
            let mut styles: Vec<(usize, [String; 2])> = Vec::new();
            for run in row["styles"].as_array().into_iter().flatten() {
                let Some(byte) = run[0].as_u64().and_then(|n| usize::try_from(n).ok()) else {
                    continue;
                };
                if byte < text.len()
                    && text.is_char_boundary(byte)
                    && styles.last().is_none_or(|(previous, _)| *previous < byte)
                    && valid_history_style(&run[1])
                {
                    styles.push((
                        byte,
                        [false, true]
                            .map(|selected| format!("\x1b[{}m", cell_style(&run[1], selected))),
                    ));
                }
            }
            Ok(copy::Line {
                text: text.into(),
                wrapped,
                styles,
            })
        })
        .collect()
}

fn history(s: &mut Connection, pane: &str) -> io::Result<copy::Copy> {
    let mut freeze = json!({"pane":pane});
    if s.styled_history {
        freeze["styles"] = json!(true);
    }
    let metadata = match call(s, "pane.history.freeze", freeze) {
        Ok(metadata) if metadata["snapshot"].as_str().is_some() => metadata,
        Ok(_) => return Err(io::Error::other("History snapshot ID missing")),
        Err(e)
            if serde_json::from_str::<Value>(&e.to_string())
                .ok()
                .is_some_and(|v| v["code"] == "METHOD_NOT_FOUND") =>
        {
            // Preserved older engines expose epoch-checked canonical history,
            // but cannot pin it. Never restart them or combine changing pages.
            let mut page = call(s, "pane.history", json!({"pane":pane,"offset":0,"lines":1}))?;
            let render = call(s, "client.render", json!({}))?;
            let panes = call(s, "pane.list", json!({"session":render["session"]}))?;
            let geometry = panes
                .as_array()
                .and_then(|rows| rows.iter().find(|p| p["id"] == pane))
                .ok_or_else(|| io::Error::other("History pane geometry unavailable"))?;
            page["cols"] = geometry["cols"].clone();
            page["cursor_row"] = json!(page["total_lines"].as_u64().unwrap_or(1).saturating_sub(1));
            page["cursor_col"] = json!(0);
            page
        }
        Err(e) => return Err(e),
    };
    let pin = metadata["snapshot"].as_str().map(str::to_owned);
    let result = (|| -> io::Result<copy::Copy> {
        let total = metadata["total_lines"]
            .as_u64()
            .filter(|n| *n > 0)
            .ok_or_else(|| io::Error::other("History snapshot is empty"))?
            as usize;
        let cols = metadata["cols"]
            .as_u64()
            .filter(|n| *n > 0 && *n <= u64::from(ruwac_protocol::TerminalLimits::CURRENT.cols))
            .ok_or_else(|| io::Error::other("History columns rejected"))?
            as usize;
        // Long-lived sessions keep the newest lines in view: at most 50,000
        // lines and 8 MiB, dropping the oldest instead of refusing.
        let mut lines = std::collections::VecDeque::new();
        // v0.1.x has no canonical rows: one row per response is the only
        // unambiguous way to retain Unicode, wide-character padding and wraps.
        let legacy_rows = pin.is_none() && metadata.get("rows").is_none();
        let mut offset = total.saturating_sub(if legacy_rows { 500 } else { 50_000 });
        // Index in the full history of the first line kept.
        let mut first = offset;
        let mut bytes = 0;
        let mut style_runs = 0;
        while offset < total {
            let mut params = json!({"pane":pane,"offset":offset,"lines":if legacy_rows {1}else{500},"epoch":metadata["epoch"]});
            if let Some(pin) = &pin {
                params["snapshot"] = json!(pin);
            }
            let page = call(s, "pane.history", params)?;
            if page["epoch"] != metadata["epoch"] || page["total_lines"] != metadata["total_lines"]
            {
                return Err(io::Error::other("Inconsistent history snapshot rejected"));
            }
            let rows = history_rows(&page, legacy_rows)?;
            let count = rows.len();
            for mut row in rows {
                bytes += row.text.len() + 1;
                if style_runs + row.styles.len() > 65_536 {
                    row.styles.clear();
                }
                style_runs += row.styles.len();
                lines.push_back(row);
                while bytes > 8 * 1024 * 1024 {
                    let old: copy::Line = lines.pop_front().expect("history contains bytes");
                    bytes -= old.text.len() + 1;
                    style_runs -= old.styles.len();
                    first += 1;
                }
            }
            let next = page["next_offset"].as_u64().unwrap_or(0) as usize;
            if next != offset + count || next <= offset || next > total {
                return Err(io::Error::other("History paging failed"));
            }
            offset = next;
        }
        let mut copied = copy::Copy::new(
            lines.into(),
            cols,
            copy::Position {
                row: (metadata["cursor_row"].as_u64().unwrap_or(0) as usize).saturating_sub(first),
                col: metadata["cursor_col"].as_u64().unwrap_or(0) as usize,
            },
            metadata["dropped_lines"].as_u64().unwrap_or(0) as usize,
            pane.into(),
        );
        if legacy_rows {
            copied.message = "Legacy daemon: newest 500 rows · Esc returns to terminal".into();
        }
        Ok(copied)
    })();
    let release = if let Some(pin) = pin {
        call(s, "pane.history.release", json!({"snapshot":pin})).map(|_| ())
    } else {
        // One final epoch check prevents accepting an output/resize race after
        // the last unpinned page. The collected client copy is immutable.
        call(
            s,
            "pane.history",
            json!({"pane":pane,"epoch":metadata["epoch"],"offset":0,"lines":1}),
        )
        .and_then(|page| {
            if page["epoch"] == metadata["epoch"] && page["total_lines"] == metadata["total_lines"]
            {
                Ok(())
            } else {
                Err(io::Error::other("History changed; retry scrollback"))
            }
        })
    };
    match result {
        Ok(value) => {
            release?;
            Ok(value)
        }
        Err(e) => Err(e),
    }
}
fn windows(s: &mut Connection, session: &str, current: &Value) -> io::Result<Mode> {
    let v = call(s, "window.list", json!({"session":session}))?;
    let data = v
        .as_array()
        .ok_or_else(|| io::Error::other("Window list missing"))?;
    if data.is_empty() || data.len() > 128 {
        return Err(io::Error::other("Window chooser bound rejected"));
    }
    let mut rows = Vec::new();
    for row in data {
        let id = row["id"]
            .as_str()
            .filter(|id| ruwac_protocol::valid_id(id, "window"))
            .ok_or_else(|| io::Error::other("Window ID rejected"))?;
        rows.push(WindowRow {
            id: id.into(),
            name: safe(row["name"].as_str().unwrap_or("Window")),
        });
    }
    let index = rows
        .iter()
        .position(|row| current.as_str() == Some(&row.id))
        .unwrap_or(0);
    Ok(Mode::Chooser {
        rows,
        index,
        typed: String::new(),
    })
}
fn plain(s: &mut Connection, v: &Value, text: &mut String) -> io::Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    let text = std::mem::take(text);
    match call(
        s,
        "client.input",
        json!({"pane":v["active_pane"],"kind":"keyboard","text":text}),
    ) {
        // Typing into restored history (e.g. after a reboot) or an exited
        // program opens a fresh shell window in the same session and delivers
        // the keys there; ended windows remain readable history.
        Err(e) if e.to_string().contains("PANE_EXITED") => {
            call(s, "window.create", json!({"session":v["session"]}))?;
            let fresh = call(s, "client.render", json!({}))?;
            // Shell startup can discard typeahead; wait for its prompt.
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            while std::time::Instant::now() < deadline {
                let screen = call(
                    s,
                    "pane.capture",
                    json!({"pane":fresh["active_pane"],"lines":50}),
                )?;
                if screen["text"]
                    .as_str()
                    .is_some_and(|t| !t.trim().is_empty())
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            call(
                s,
                "client.input",
                json!({"pane":fresh["active_pane"],"kind":"keyboard","text":text}),
            )?;
            Ok(())
        }
        other => other.map(|_| ()),
    }
}
fn command(
    s: &mut Connection,
    session: &str,
    snapshot: &Value,
    text: &str,
    mode: &mut Mode,
) -> io::Result<()> {
    let trimmed = text.trim();
    let (name, arg) = trimmed
        .split_once(char::is_whitespace)
        .unwrap_or((trimmed, ""));
    let name = ruwac_protocol::screen_command(name);
    let arg = if name == "split" && arg.trim() == "-v" {
        "vertical"
    } else if name == "split" && arg.trim().is_empty() {
        "horizontal"
    } else {
        arg.trim()
    };
    if !arg.is_empty() && !matches!(name, "select" | "rename" | "split" | "size") {
        return Err(io::Error::other("This command takes no arguments"));
    }
    match name {
        "size" => match arg {
            "claim" => sizing_controls::claim(s, session)?,
            "takeover" => *mode = sizing_controls::prompt(s, session, true)?,
            "release" => sizing_controls::Action::Release.apply(s, session)?,
            _ => return Err(io::Error::other("size requires claim, takeover or release")),
        },
        "" => (),
        "new" => {
            call(s, "window.create", json!({"session":session}))?;
        }
        "next" | "prev" => {
            call(
                s,
                "window.cycle",
                json!({"session":session,"previous":name=="prev"}),
            )?;
        }
        "other" => {
            call(s, "window.previous", json!({"session":session}))?;
        }
        "select" => {
            let index: usize = arg
                .parse()
                .map_err(|_| io::Error::other("select requires a window index"))?;
            let rows = call(s, "window.list", json!({"session":session}))?;
            let row = rows
                .as_array()
                .and_then(|a| a.get(index))
                .ok_or_else(|| io::Error::other("Window index out of range"))?;
            call(s, "window.select", json!({"window":row["id"]}))?;
        }
        "rename" => {
            if arg.is_empty() {
                return Err(io::Error::other("rename requires a name"));
            }
            call(
                s,
                "window.rename",
                json!({"window":snapshot["window"],"name":arg}),
            )?;
        }
        "split" => {
            if !matches!(arg, "horizontal" | "vertical") {
                return Err(io::Error::other("split requires horizontal or vertical"));
            }
            call(
                s,
                "pane.create",
                json!({"window":snapshot["window"],"orientation":arg}),
            )?;
        }
        "zoom" | "only" => {
            call(
                s,
                "pane.layout",
                json!({"window":snapshot["window"],"zoom":name == "only" || snapshot["zoom"]!=true}),
            )?;
        }
        "copy" => {
            *mode = Mode::Copy(history(
                s,
                snapshot["active_pane"]
                    .as_str()
                    .ok_or_else(|| io::Error::other("Active pane missing"))?,
            )?)
        }
        "paste" => {
            call(s, "buffer.paste", json!({"pane":snapshot["active_pane"]}))?;
        }
        "kill" | "quit" => {
            let rows = call(s, "pane.list", json!({"session":session}))?;
            let panes = rows
                .as_array()
                .ok_or_else(|| io::Error::other("Pane list unavailable"))?
                .iter()
                .filter(|p| name == "quit" || p["window"] == snapshot["window"])
                .filter_map(|p| p["id"].as_str().map(str::to_owned))
                .collect();
            *mode = Mode::Confirm {
                action: Confirmation::ClosePanes(panes),
                label: if name == "quit" {
                    "Close ALL windows in this session"
                } else {
                    "Kill this window and its programs"
                }
                .into(),
            };
        }
        "focus" => {
            let panes = snapshot["panes"]
                .as_array()
                .filter(|p| !p.is_empty())
                .ok_or_else(|| io::Error::other("Pane list empty"))?;
            let i = panes
                .iter()
                .position(|p| p["id"] == snapshot["active_pane"])
                .unwrap_or(0);
            call(
                s,
                "pane.select",
                json!({"pane":panes[(i+1)%panes.len()]["id"]}),
            )?;
        }
        "windows" => *mode = windows(s, session, &snapshot["window"])?,
        "help" => *mode = Mode::Help(0),
        "detach" => {
            call(s, "session.detach", json!({}))?;
            STOP.store(true, Ordering::Relaxed);
        }
        _ => {
            return Err(io::Error::other(
                "Unknown command; help lists implemented commands",
            ));
        }
    }
    Ok(())
}
fn draw_mode(
    mode: &mut Mode,
    snapshot: &Value,
    size: (u16, u16),
    status: &str,
    config: &Config,
    cache: &mut DrawCache,
) -> io::Result<()> {
    if matches!(mode, Mode::Live) {
        return draw(
            snapshot,
            &format!(
                "{}{}{} · {}",
                config.label(),
                engine_note(),
                update_notice(),
                status
            ),
            cache,
        );
    }
    cache.clear();
    let height = size.0 as usize;
    let columns = size.1 as usize;
    let mut out = if let Mode::Copy(copy) = mode {
        copy.preserve_live_styles(snapshot);
        copy.render(height, columns)
    } else {
        let mut out = String::from(
            "\x1b[?25l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[0m\x1b[H\x1b[2J",
        );
        match mode {
            Mode::Chooser { rows, index, .. } => {
                let top = index.saturating_sub(height.saturating_sub(1));
                for (y, row) in rows.iter().enumerate().skip(top).take(height) {
                    out.push_str(&format!(
                        "\x1b[{};1H{}{}\x1b[0m",
                        y - top + 1,
                        if y == *index { "\x1b[7m" } else { "" },
                        copy::clip(&format!("{:>3}  {}", y, row.name), columns)
                    ));
                }
                out.push_str(&format!(
                    "\x1b[{};1H{STATUS_STYLE}{}\x1b[0m",
                    height + 1,
                    copy::clip(
                        &format!(
                            "WINDOWS · arrows/digits, Enter select, Esc cancel · {}",
                            status
                        ),
                        columns
                    )
                ));
            }
            Mode::Confirm { label, .. } => {
                out.push_str(&format!(
                    "\x1b[{};1H{STATUS_STYLE}{}\x1b[0m",
                    height + 1,
                    copy::clip(
                        &format!("{label}? y confirms; any other key cancels"),
                        columns
                    )
                ));
            }
            Mode::Prompt(text) => {
                out.push_str(&copy::clip("RUWAC command · help · new · next/prev · other · select N · rename NAME · split horizontal/vertical · zoom · copy · paste · detach",columns));
                out.push_str(&format!(
                    "\x1b[{};1H:{}\x1b[?25h",
                    height + 1,
                    copy::clip(text, columns.saturating_sub(1))
                ));
            }
            Mode::Help(offset) => {
                let text = format!(
                    "RUWAC Screen controls (prefix {})\nc new window; n/p next/previous; double prefix forwards to nested terminal; o previous window\na literal configured prefix; d detach; 0–9 select window\nS horizontal split; | vertical split; Tab change pane; z zoom\n[ copy/search; ] internal paste; \" window chooser; : command\nCopy: arrows/hjkl; g/G and Home/End; 0/^/$; w/b/e\nPage Up/Down or Ctrl+B/F; Ctrl+U/D half page; H/M/L viewport\nSpace or Enter first mark; move then mark again to copy\n/ forward search; ? reverse; n/N repeat; searches wrap\nv rectangular selection; c/C left/right margins; Esc cancel\nCounts before movement; Unicode graphemes stay intact\nInternal copy buffer is separate from desktop clipboard\nAuto-update (from shell): ruwac update -a on|off|status\nUpdates preserve running daemons and applications\nCopy snapshot: newest 8 MiB/50,000 rows; selection cap 256 KiB\nCommands: new, next, prev, other, select N, rename NAME\nsplit horizontal/vertical, zoom, copy, paste, windows, help, detach\nSizing: size claim, size takeover (confirm), size release\nRUWAC_SHORTCUTS prefix: <Control>a through <Control>z\nRUWAC_KEYMAP remaps one prefix key to an implemented key\nCtrl/arrow escape sequences go to applications outside modals\nModal paste/mouse cannot reach a child; search/prompt paste is text\nEsc/Enter close help; arrows/Page Up/Down scroll",
                    config.label()
                );
                let lines: Vec<_> = text.lines().collect();
                *offset = (*offset).min(lines.len().saturating_sub(height));
                for (y, line) in lines.iter().skip(*offset).take(height).enumerate() {
                    out.push_str(&format!("\x1b[{};1H{}", y + 1, copy::clip(line, columns)));
                }
                out.push_str(&format!(
                    "\x1b[{};1H{STATUS_STYLE}HELP · Esc/Enter exit\x1b[0m",
                    height + 1
                ));
            }
            _ => (),
        }
        out
    };
    if !status.is_empty() && !matches!(mode, Mode::Copy(_) | Mode::Chooser { .. }) {
        out.push_str(&format!(
            "\x1b[{};1H{STATUS_STYLE}{}\x1b[0m",
            height + 1,
            copy::clip(status, columns)
        ));
    }
    let mut stdout = io::stdout().lock();
    stdout.write_all(out.as_bytes())?;
    stdout.flush()
}

fn verified_connect(socket: &Path) -> io::Result<Connection> {
    verified_path(socket)?;
    verified_stream(UnixStream::connect(socket)?).map(Connection::new)
}

fn verified_path(socket: &Path) -> io::Result<()> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    for (path, mode) in [
        (
            socket
                .parent()
                .ok_or_else(|| io::Error::other("Socket parent missing"))?,
            0o700,
        ),
        (socket, 0o600),
    ] {
        let m = std::fs::symlink_metadata(path)?;
        if m.uid() != unsafe { libc::geteuid() }
            || m.mode() & 0o777 != mode
            || m.file_type().is_symlink()
        {
            return Err(io::Error::other("Socket ownership/mode rejected"));
        }
    }
    if !std::fs::symlink_metadata(socket)?.file_type().is_socket() {
        return Err(io::Error::other("Not a socket"));
    }
    Ok(())
}

fn verified_stream(s: UnixStream) -> io::Result<UnixStream> {
    ruwac_pty::platform::same_user_peer(&s)?;
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    s.set_write_timeout(Some(Duration::from_secs(5)))?;
    Ok(s)
}
fn expired_input(decoder: &mut Decoder, since_input: Duration) -> Vec<Input> {
    if since_input > Duration::from_millis(40) {
        decoder.escape_timeout()
    } else {
        vec![]
    }
}

fn panes_ended(panes: &Value) -> bool {
    panes.as_array().is_some_and(|panes| {
        !panes.is_empty() && panes.iter().all(|pane| pane["ended"] == true)
    })
}

fn finish_desktop_terminal(connection: &mut Connection) -> io::Result<()> {
    let _ = call(connection, "session.detach", json!({}));
    let mut stdout = io::stdout().lock();
    stdout.write_all(b"\x1b]7780;session-ended\x07")?;
    stdout.flush()
}

pub fn attach(socket: &Path, session: &str) -> io::Result<()> {
    attach_with_window(socket, session, None)
}
pub fn attach_with_window(socket: &Path, session: &str, window: Option<&str>) -> io::Result<()> {
    attach_with_role(socket, session, window, false)
}
pub fn attach_with_role(
    socket: &Path,
    session: &str,
    window: Option<&str>,
    viewer: bool,
) -> io::Result<()> {
    STOP.store(false, Ordering::Relaxed);
    let config = Config::load()?;
    let mut s = verified_connect(socket)?;
    s.render_links = std::env::var("RUWAC_DESKTOP_LINKS").as_deref() == Ok("1");
    let panes = call(&mut s, "pane.list", json!({"session":session}))?;
    let mut ancestor = std::process::id();
    for _ in 0..128 {
        if panes.as_array().is_some_and(|rows| {
            rows.iter()
                .any(|p| p["ended"] != true && p["pid"].as_u64() == Some(ancestor as u64))
        }) {
            return Err(io::Error::other(
                "Cannot attach a session from inside its own pane; use -S with a different session name for nesting",
            ));
        }
        #[cfg(target_os = "linux")]
        let parent = std::fs::read_to_string(format!("/proc/{ancestor}/stat")).ok()
            .and_then(|stat| stat.rsplit_once(") ").and_then(|(_, tail)| tail.split_whitespace().nth(1))
                .and_then(|p| p.parse::<u32>().ok()));
        #[cfg(target_os = "macos")]
        let parent = ruwac_pty::platform::mac::process(ancestor).map(|process| process.parent);
        let Some(parent) = parent else { break; };
        if parent == 0 || parent == ancestor {
            break;
        }
        ancestor = parent;
    }
    let capabilities = call(&mut s, "capabilities", json!({}))?;
    s.styled_history = capabilities["history_style_encoding"] == "runs-v1";
    let limits = ruwac_protocol::TerminalLimits::advertised(&capabilities);
    if viewer && capabilities["non_sizing_viewer"] != 1 {
        return Err(io::Error::other(
            "This daemon cannot attach a non-sizing viewer; update it or choose an ordinary attachment explicitly",
        ));
    }
    if let Some(window) = window {
        if !ruwac_protocol::valid_id(window, "window")
            || !call(&mut s, "window.list", json!({"session":session}))?
                .as_array()
                .is_some_and(|rows| rows.iter().any(|w| w["id"].as_str() == Some(window)))
        {
            return Err(io::Error::other(
                "Requested window does not belong to the selected session",
            ));
        }
    }
    // The native workspace needs the final frame and persistent daemon history.
    // An ordinary TUI still uses the alternate screen and retires completed panes.
    let keep_ended = window.is_none() && !viewer
        && std::env::var("RUWAC_DESKTOP_KEEP_ENDED").as_deref() == Ok("1");
    let _raw = Raw::enter(!keep_ended)?;
    let mut screen_size = terminal_dimensions();
    // Left-button press on a pane without mouse support: (pane, column, row).
    let mut drag: Option<(String, usize, usize)> = None;
    // A left press held back from an agent that tracks
    // the mouse: a drag selects in this client, a plain click is delivered
    // on release.
    let mut agent_press: Option<(String, Value)> = None;
    let mut clicks = double_click::Clicks::default();
    let mut primary_paste: Option<PendingPrimary> = None;
    let mut size = dimensions(limits);
    let attached = call(
        &mut s,
        "session.attach",
        json!({"session":session,"rows":size.0,"cols":size.1,"size_role":if viewer {"viewer"} else {"legacy"}}),
    )?;
    let desktop_sizing = attached["size_policy"] == "controller_owned"
        && std::env::var("RUWAC_DESKTOP_SIZING").as_deref() == Ok("1");
    if let Some(window) = window {
        call(&mut s, "window.select", json!({"window":window}))?;
    }
    let (tx, rx) = mpsc::sync_channel(64);
    let output_wake = output_wakeup::OutputWake::new(socket, tx.clone());
    std::thread::spawn(move || {
        let mut stdin = io::stdin().lock();
        let mut b = [0; 8192];
        loop {
            match stdin.read(&mut b) {
                Ok(0) | Err(_) => {
                    let _ = tx.send(output_wakeup::Ingress::End);
                    break;
                }
                Ok(n) => {
                    if tx
                        .send(output_wakeup::Ingress::Bytes(b[..n].to_vec()))
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
    });
    let mut local_image: Option<local_image::Pending> = None;
    let mut decoder = Decoder::default();
    let mut prefix = false;
    let mut mode = Mode::Live;
    let mut snapshot = call(&mut s, "client.render", json!({}))?;
    let desktop_copy = cfg!(target_os = "macos")
        && std::env::var("RUWAC_DESKTOP_COPY").as_deref() == Ok("1");
    if desktop_sizing || desktop_copy {
        let mut stdout = io::stdout().lock();
        if desktop_sizing {
            stdout.write_all(sizing_controls::READY)?;
        }
        if desktop_copy {
            stdout.write_all(desktop_controls::TEXT_READY)?;
        }
        stdout.flush()?;
    }
    let mut labels = status_commands::Labels::default();
    labels.refresh(&mut snapshot, |m, p| call(&mut s, m, p));
    let mut running_windows = HashSet::new();
    observe_running_window(&snapshot, &mut running_windows);
    let mut clipboard_seen = clipboard_offers(&snapshot);
    let mut status = String::new();
    let mut draw_cache = DrawCache::default();
    draw_mode(
        &mut mode,
        &snapshot,
        size,
        &status,
        &config,
        &mut draw_cache,
    )?;
    if keep_ended && panes_ended(&snapshot["panes"])
        && panes_ended(&call(&mut s, "pane.list", json!({"session":session}))?)
    {
        return finish_desktop_terminal(&mut s);
    }
    let mut rendered = Instant::now();
    let mut commands_refreshed = Instant::now();
    let mut input_at = Instant::now();
    // Pointer row/column, scroll tick and last vertical movement. A horizontal
    // selection along an edge must not turn into a request to scroll history.
    let mut copy_drag: Option<(usize, usize, Instant, std::cmp::Ordering)> = None;
    while !STOP.load(Ordering::Relaxed) {
        // Briefly poll faster after input so local echo is not delayed by the
        // ordinary output refresh cadence. Quiet terminals keep their old rate.
        let wait = refresh::input_wait(input_at.elapsed(), rendered.elapsed());
        if !matches!(mode, Mode::Live) || !refresh::recently_active(input_at.elapsed()) {
            output_wake.disarm();
        }
        let mut output_ready = false;
        let events = match rx.recv_timeout(wait) {
            Ok(output_wakeup::Ingress::Bytes(b)) => {
                input_at = Instant::now();
                if matches!(mode, Mode::Live) {
                    output_wake.arm();
                }
                decoder.feed(&b)
            }
            Ok(output_wakeup::Ingress::End) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Ok(output_wakeup::Ingress::Output) => {
                output_wake.received();
                output_ready =
                    matches!(mode, Mode::Live) && refresh::recently_active(input_at.elapsed());
                expired_input(&mut decoder, input_at.elapsed())
            }
            Err(mpsc::RecvTimeoutError::Timeout) => expired_input(&mut decoder, input_at.elapsed()),
        };
        let mut dirty = !events.is_empty();
        for event in events {
            if !matches!(&event, Input::Mouse(_)) {
                clicks.clear();
            }
            // Closing a desktop popover can report pointer motion after the
            // paste key. Keep the offer on buttonless motion, ignoring the
            // Shift, Alt and Ctrl bits. Presses, drags and scrolling still cancel.
            if !matches!(&event, Input::Mouse(bytes) if sgr_mouse(bytes)
                .is_some_and(|(button, _, _, release)| !release && button & !0b1_1100 == 35))
            {
                local_image = None;
            }
            if matches!(
                &event,
                Input::Keyboard(_) | Input::Paste(_) | Input::Rejected(_)
            ) || matches!(&event, Input::Mouse(bytes) if sgr_mouse(bytes)
                    .is_some_and(|(button, _, _, release)| !release && button != 1 && button & 32 == 0))
            {
                primary_paste = None;
            }
            match event {
                Input::PrimaryPending => {
                    if let Some(request) = primary_paste.as_mut() {
                        request.phase = PrimaryPhase::WaitingForDesktop;
                        request.deadline = Instant::now() + Duration::from_secs(6);
                    }
                }
                event @ (Input::Selection(_) | Input::PrimaryReply(_)) => {
                    let legacy = matches!(event, Input::Selection(_));
                    if primary_paste.as_ref().is_some_and(|request| {
                        (!legacy || request.phase == PrimaryPhase::Legacy)
                            && snapshot["active_pane"].as_str() == Some(request.pane.as_str())
                    }) {
                        let request = primary_paste.take().unwrap();
                        let text = match event {
                            Input::Selection(text) | Input::PrimaryReply(text) => text,
                            _ => unreachable!(),
                        };
                        if text.is_empty() {
                            status = "Desktop PRIMARY has no text".into();
                        } else if let Err(e) = call(
                            &mut s,
                            "client.input",
                            json!({"pane":request.pane,"kind":"paste","text":text}),
                        ) {
                            status = e.to_string();
                        }
                    }
                }
                Input::SizingMenu => {
                    if desktop_sizing && matches!(mode, Mode::Live) {
                        prefix = false;
                        match sizing_controls::prompt(&mut s, session, false) {
                            Ok(prompt) => {
                                mode = prompt;
                                status.clear();
                            }
                            Err(error) => status = error.to_string(),
                        }
                    }
                }
                Input::SelectText => {
                    if desktop_copy && matches!(mode, Mode::Live) {
                        prefix = false;
                        drag = None;
                        agent_press = None;
                        primary_paste = None;
                        match command(&mut s, session, &snapshot, "copy", &mut mode) {
                            Ok(_) => status.clear(),
                            Err(error) => status = error.to_string(),
                        }
                    }
                }
                Input::Rejected(e) => {
                    prefix = false;
                    status = e.into();
                    if let Mode::Copy(c) = &mut mode {
                        c.message = status.clone();
                    }
                }
                Input::Mouse(b) => {
                    if let Mode::Copy(c) = &mut mode {
                        clicks.clear();
                        // Scrollback opened by the wheel or a drag.
                        let Some((button, x, y, release)) = sgr_mouse(&b) else {
                            continue;
                        };
                        let (height, row, col) = (
                            size.0 as usize,
                            y.saturating_sub(1) as usize,
                            x.saturating_sub(1) as usize,
                        );
                        match button {
                            64 => c.scroll(-3, height),
                            65 => {
                                c.scroll(3, height);
                                if c.at_bottom(height) && c.anchor.is_none() {
                                    mode = Mode::Live;
                                    status.clear();
                                }
                            }
                            0 if !release => {
                                c.point(row, col);
                                c.mark();
                                copy_drag =
                                    Some((row, col, Instant::now(), std::cmp::Ordering::Equal));
                            }
                            0 | 32 => {
                                c.point(row, col);
                                if let Some((last_row, last_col, _, direction)) = copy_drag.as_mut()
                                {
                                    if row != *last_row {
                                        *direction = row.cmp(last_row);
                                    }
                                    *last_row = row;
                                    *last_col = col;
                                }
                                if release && c.anchor.is_some() {
                                    copy_drag = None;
                                    let text = c.selected(MAX_TEXT).map_err(io::Error::other)?;
                                    let bytes = text.len();
                                    offer_selection(&text);
                                    call(
                                        &mut s,
                                        "buffer.set",
                                        json!({"session":session,"text":text}),
                                    )?;
                                    mode = Mode::Live;
                                    status = format!("Copied {bytes} bytes; middle-click pastes");
                                }
                            }
                            _ => (),
                        }
                        continue;
                    }
                    if matches!(mode, Mode::Live) {
                        let (bar, target) = status_mouse(
                            &snapshot,
                            &b,
                            screen_size,
                            &format!(
                                "{}{}{} · {}",
                                config.label(),
                                engine_note(),
                                update_notice(),
                                status
                            ),
                        );
                        if bar {
                            clicks.clear();
                            if let Some(window) = target {
                                call(&mut s, "window.select", json!({"window":window}))?;
                                snapshot = call(&mut s, "client.render", json!({}))?;
                                prefix = false;
                                status.clear();
                            }
                            continue;
                        }
                        // Route to the pane under the pointer, in that pane's
                        // coordinates; the engine encodes it for the program.
                        let Some((pane, event, wants)) = route_mouse(&snapshot, &b) else {
                            continue;
                        };
                        let press = event["release"] != true
                            && event["button"].as_u64().is_some_and(|b| b & 32 == 0);
                        if press && snapshot["active_pane"].as_str() != Some(pane.as_str()) {
                            call(&mut s, "pane.select", json!({"pane":pane}))?;
                            snapshot = call(&mut s, "client.render", json!({}))?;
                        }
                        // Middle-click (touchpad three-finger tap) always
                        // pastes; programs that track the mouse never use it
                        // and would swallow the paste.
                        let code = event["button"].as_u64().unwrap_or(0);
                        let released = event["release"] == true;
                        let middle = matches!(code, 1 | 33);
                        // In an agent's pane a plain left drag selects text
                        // here (their own highlight never reaches the desktop
                        // selection); clicks, wheel and hover still reach the
                        // agent. Other mouse programs keep their drags.
                        if code == 0 && !released {
                            agent_press = if wants {
                                call(&mut s, "agent.probe", json!({"pane":pane}))
                                    .ok()
                                    .filter(|probe| {
                                        probe["process_detected"] == true
                                            && matches!(
                                                probe["adapter"].as_str(),
                                                Some("codex" | "claude" | "kimi")
                                            )
                                    })
                                    .map(|_| (pane.clone(), event.clone()))
                            } else {
                                None
                            };
                        }
                        let selecting = agent_press.is_some() && matches!(code, 0 | 32);
                        if wants && code == 0 && released {
                            if let Some((start, press)) = agent_press.take() {
                                // No drag happened: deliver the held click.
                                if start == pane && drag.is_some() {
                                    for click in [press, event.clone()] {
                                        let _ = call(
                                            &mut s,
                                            "client.input",
                                            json!({"pane":pane,"kind":"mouse","text":"","mouse_event":click}),
                                        );
                                    }
                                }
                            }
                        }
                        if wants && !middle && !selecting {
                            clicks.clear();
                            let result = call(
                                &mut s,
                                "client.input",
                                json!({"pane":pane,"kind":"mouse","text":"","mouse_event":event}),
                            );
                            if let Err(e) = result {
                                status = e.to_string();
                            }
                            continue;
                        }
                        // A program without mouse support (e.g. a shell): the
                        // wheel opens scrollback, a drag selects into the
                        // session buffer and a middle-click pastes it.
                        let height = size.0 as usize;
                        let (x, y) = (
                            event["x"].as_u64().unwrap_or(1).saturating_sub(1) as usize,
                            event["y"].as_u64().unwrap_or(1).saturating_sub(1) as usize,
                        );
                        let release = event["release"] == true;
                        let button = event["button"].as_u64().unwrap_or(0);
                        if button == 0 && release {
                            clicks.release(&pane, x, y, Instant::now());
                        } else if button != 0 {
                            clicks.clear();
                        }
                        match button {
                            64 => match history(&mut s, &pane) {
                                Ok(mut c) => {
                                    c.align_bottom(height);
                                    c.scroll(-3, height);
                                    mode = Mode::Copy(c);
                                }
                                Err(e) => status = format!("Scrollback unavailable: {e}"),
                            },
                            0 if !release => {
                                if clicks.press(&pane, x, y, Instant::now()) {
                                    drag = None;
                                    let rows = snapshot["panes"]
                                        .as_array()
                                        .and_then(|p| p.iter().find(|p| p["id"] == pane.as_str()))
                                        .and_then(|p| p["rect"]["rows"].as_u64())
                                        .unwrap_or(height as u64)
                                        as usize;
                                    match history(&mut s, &pane) {
                                        Ok(mut c) => {
                                            c.align_bottom(rows);
                                            c.point(y, x);
                                            if let Some((text, byte)) =
                                                mouse_word_source(&snapshot, &pane, y, x)
                                                && c.select_word(byte, &text)
                                            {
                                                match c.selected(MAX_TEXT) {
                                                    Ok(text) => {
                                                        let bytes = text.len();
                                                        offer_selection(&text);
                                                        call(
                                                            &mut s,
                                                            "buffer.set",
                                                            json!({"session":session,"text":text}),
                                                        )?;
                                                        status = format!(
                                                            "Copied {bytes} bytes; middle-click pastes"
                                                        );
                                                    }
                                                    Err(e) => {
                                                        status =
                                                            format!("Selection unavailable: {e}")
                                                    }
                                                }
                                            }
                                        }
                                        Err(e) => status = format!("Selection unavailable: {e}"),
                                    }
                                } else {
                                    drag = Some((pane.clone(), x, y));
                                }
                            }
                            // GTK can emit a held-button motion in the same cell.
                            // Keep the original agent press available for its click release.
                            32 if selecting
                                && drag.as_ref().is_some_and(|(start, sx, sy)| {
                                    start == &pane && (*sx, *sy) == (x, y)
                                }) => {}
                            32 => {
                                if let Some((start_pane, sx, sy)) = drag.take() {
                                    if start_pane == pane {
                                        let rows = snapshot["panes"]
                                            .as_array()
                                            .and_then(|p| {
                                                p.iter().find(|p| p["id"] == pane.as_str())
                                            })
                                            .and_then(|p| p["rect"]["rows"].as_u64())
                                            .unwrap_or(height as u64)
                                            as usize;
                                        // Pane row r is history line len-rows+r.
                                        let offset = height.saturating_sub(rows);
                                        match history(&mut s, &pane) {
                                            Ok(mut c) => {
                                                c.align_bottom(height);
                                                c.point(offset + sy, sx);
                                                c.mark();
                                                c.point(offset + y, x);
                                                // Copy mode fills the client, so retain the
                                                // physical pointer position rather than the
                                                // source pane's history-alignment offset.
                                                copy_drag = sgr_mouse(&b).map(|(_, px, py, _)| {
                                                    (
                                                        py.saturating_sub(1) as usize,
                                                        px.saturating_sub(1) as usize,
                                                        Instant::now(),
                                                        y.cmp(&sy),
                                                    )
                                                });
                                                mode = Mode::Copy(c);
                                            }
                                            Err(e) => {
                                                status = format!("Selection unavailable: {e}")
                                            }
                                        }
                                    }
                                }
                            }
                            1 if !release => {
                                request_primary(false)?;
                                primary_paste = Some(PendingPrimary {
                                    pane: pane.clone(),
                                    phase: PrimaryPhase::Negotiating,
                                    deadline: Instant::now() + Duration::from_millis(400),
                                });
                            }
                            _ => {
                                if release {
                                    drag = None;
                                }
                            }
                        }
                    }
                }
                Input::Paste(b) => {
                    prefix = false;
                    match String::from_utf8(b) {
                        Ok(text) => match &mut mode {
                            Mode::Live => {
                                if let Err(e) = call(
                                    &mut s,
                                    "client.input",
                                    json!({"pane":snapshot["active_pane"],"kind":"paste","text":text}),
                                ) {
                                    status = e.to_string();
                                }
                            }
                            Mode::Copy(c) => c.paste_query(&text),
                            Mode::Prompt(prompt) => {
                                for c in text.chars().filter(|c| !c.is_control()) {
                                    if prompt.len() + c.len_utf8() > 4096 {
                                        break;
                                    }
                                    prompt.push(c);
                                }
                                status.clear();
                            }
                            _ => status = "Paste ignored in this view".into(),
                        },
                        Err(e) => status = e.to_string(),
                    }
                }
                Input::Keyboard(b) => {
                    let text = String::from_utf8(b).map_err(io::Error::other)?;
                    let mut pending = String::new();
                    for key in copy::keys(&text) {
                        local_image = None;
                        if matches!(mode, Mode::Live)
                            && !prefix
                            && matches!(key, copy::Key::Char('\x16'))
                        {
                            if !pending.is_empty() {
                                plain(&mut s, &snapshot, &mut pending)?;
                            }
                            match local_image::Pending::begin(&mut s, &snapshot) {
                                Ok(Some(image)) => {
                                    local_image = Some(image);
                                    continue;
                                }
                                Ok(None) => (),
                                Err(error) => {
                                    status = error.to_string();
                                    continue;
                                }
                            }
                        }
                        let mut refresh = false;
                        let result = (|| -> io::Result<()> {
                            match &mut mode {
                                Mode::Confirm { .. } => {
                                    let Mode::Confirm { action, .. } =
                                        std::mem::replace(&mut mode, Mode::Live)
                                    else {
                                        unreachable!()
                                    };
                                    refresh = true;
                                    status.clear();
                                    if matches!(key, copy::Key::Char('y' | 'Y')) {
                                        match action {
                                            Confirmation::Sizing(action) => {
                                                action.apply(&mut s, session)?;
                                            }
                                            Confirmation::ClosePanes(panes) => {
                                                for pane in panes {
                                                    call(&mut s, "pane.close", json!({"pane":pane}))?;
                                                }
                                                if call(&mut s, "session.list", json!({}))?
                                                    .as_array()
                                                    .is_none_or(|rows| {
                                                        !rows.iter().any(|r| r["id"] == session)
                                                    })
                                                {
                                                    STOP.store(true, Ordering::Relaxed);
                                                }
                                            }
                                        }
                                    }
                                }
                                Mode::Copy(c) => match c.key(&key, size.0 as usize) {
                                    copy::Action::Cancel => {
                                        mode = Mode::Live;
                                        status = "Copy cancelled; buffer unchanged".into();
                                        refresh = true;
                                    }
                                    copy::Action::Save => {
                                        let text =
                                            c.selected(MAX_TEXT).map_err(io::Error::other)?;
                                        let bytes = text.len();
                                        call(
                                            &mut s,
                                            "buffer.set",
                                            json!({"session":session,"text":text}),
                                        )?;
                                        mode = Mode::Live;
                                        status = format!("Copied {bytes} bytes internally");
                                        refresh = true;
                                    }
                                    _ => (),
                                },
                                Mode::Chooser { rows, index, typed } => {
                                    if key.escape() || matches!(key, copy::Key::Char('q' | '\x03'))
                                    {
                                        mode = Mode::Live;
                                        status = "Window choice cancelled".into();
                                        refresh = true;
                                    } else {
                                        match &key {
                                            copy::Key::Char('\r' | '\n') => {
                                                call(
                                                    &mut s,
                                                    "window.select",
                                                    json!({"window":rows[*index].id}),
                                                )?;
                                                mode = Mode::Live;
                                                status.clear();
                                                refresh = true;
                                            }
                                            copy::Key::Char('j' | '\x0e') => {
                                                *index = (*index + 1).min(rows.len() - 1);
                                                typed.clear();
                                            }
                                            copy::Key::Char('k' | '\x10') => {
                                                *index = index.saturating_sub(1);
                                                typed.clear();
                                            }
                                            copy::Key::Char('g') => {
                                                *index = 0;
                                                typed.clear();
                                            }
                                            copy::Key::Char('G') => {
                                                *index = rows.len() - 1;
                                                typed.clear();
                                            }
                                            copy::Key::Char(c @ '0'..='9') => {
                                                if typed.len() >= 3 {
                                                    typed.clear();
                                                }
                                                typed.push(*c);
                                                if let Ok(n) = typed.parse::<usize>() {
                                                    if n < rows.len() {
                                                        *index = n;
                                                    }
                                                }
                                            }
                                            copy::Key::Sequence(seq) => {
                                                typed.clear();
                                                match seq.as_str() {
                                                    "\x1b[A" | "\x1bOA" => {
                                                        *index = index.saturating_sub(1)
                                                    }
                                                    "\x1b[B" | "\x1bOB" => {
                                                        *index = (*index + 1).min(rows.len() - 1)
                                                    }
                                                    "\x1b[5~" => {
                                                        *index =
                                                            index.saturating_sub(size.0 as usize)
                                                    }
                                                    "\x1b[6~" => {
                                                        *index = (*index + size.0 as usize)
                                                            .min(rows.len() - 1)
                                                    }
                                                    _ => (),
                                                }
                                            }
                                            _ => (),
                                        }
                                    }
                                }
                                Mode::Prompt(prompt) => {
                                    if key.escape() || matches!(key, copy::Key::Char('\x03')) {
                                        mode = Mode::Live;
                                        status = "Command cancelled".into();
                                        refresh = true;
                                    } else {
                                        match &key {
                                            copy::Key::Char('\r' | '\n') => {
                                                let text = prompt.clone();
                                                let mut next = Mode::Live;
                                                command(
                                                    &mut s, session, &snapshot, &text, &mut next,
                                                )?;
                                                mode = next;
                                                status.clear();
                                                refresh = true;
                                            }
                                            copy::Key::Char('\x7f' | '\x08') => {
                                                copy::backspace(prompt);
                                                status.clear();
                                            }
                                            copy::Key::Char(c) if !c.is_control() => {
                                                if prompt.len() + c.len_utf8() <= 4096 {
                                                    prompt.push(*c);
                                                }
                                                status.clear();
                                            }
                                            _ => (),
                                        }
                                    }
                                }
                                Mode::Help(offset) => {
                                    if key.escape()
                                        || matches!(key, copy::Key::Char('\r' | '\n' | 'q' | '?'))
                                    {
                                        mode = Mode::Live;
                                        status.clear();
                                        refresh = true;
                                    } else {
                                        match &key {
                                            copy::Key::Char('j') => *offset += 1,
                                            copy::Key::Char('k') => {
                                                *offset = offset.saturating_sub(1)
                                            }
                                            copy::Key::Sequence(seq) => match seq.as_str() {
                                                "\x1b[A" => *offset = offset.saturating_sub(1),
                                                "\x1b[B" => *offset += 1,
                                                "\x1b[5~" => {
                                                    *offset = offset.saturating_sub(size.0 as usize)
                                                }
                                                "\x1b[6~" => *offset += size.0 as usize,
                                                _ => (),
                                            },
                                            _ => (),
                                        }
                                    }
                                }
                                Mode::Live => {
                                    // Alt+0…9 selects window 0…9, as labelled in the status bar.
                                    if let Some(index) = alt_digit(&key).filter(|_| !prefix) {
                                        plain(&mut s, &snapshot, &mut pending)?;
                                        let rows = call(
                                            &mut s,
                                            "window.list",
                                            json!({"session":session}),
                                        )?;
                                        match rows.as_array().and_then(|a| a.get(index)) {
                                            Some(row) => {
                                                call(
                                                    &mut s,
                                                    "window.select",
                                                    json!({"window":row["id"]}),
                                                )?;
                                                snapshot =
                                                    call(&mut s, "client.render", json!({}))?;
                                                status.clear();
                                            }
                                            None => status = format!("No window {index}"),
                                        }
                                        refresh = true;
                                        return Ok(());
                                    }
                                    if prefix {
                                        prefix = false;
                                        plain(&mut s, &snapshot, &mut pending)?;
                                        status.clear();
                                        if matches!(&key,copy::Key::Char(c)if *c as u32==config.prefix as u32)
                                        {
                                            if config.double_prefix_previous {
                                                call(
                                                    &mut s,
                                                    "window.previous",
                                                    json!({"session":session}),
                                                )?;
                                            } else {
                                                call(
                                                    &mut s,
                                                    "client.input",
                                                    json!({"pane":snapshot["active_pane"],"kind":"keyboard","text":(config.prefix as char).to_string()}),
                                                )?;
                                            }
                                        } else {
                                            let key = if key.escape() {
                                                copy::Key::Char('\x1b')
                                            } else {
                                                key
                                            };
                                            let copy::Key::Char(mut binding) = key else {
                                                return Err(io::Error::other(
                                                    "Unsupported prefix key; ? opens help",
                                                ));
                                            };
                                            binding = ruwac_protocol::screen_key(binding);
                                            if binding != '\t'
                                                && (1..=26).contains(&(binding as u32))
                                            {
                                                binding = (binding as u8 + b'a' - 1) as char;
                                            }
                                            binding = ruwac_protocol::screen_key(
                                                *config.remaps.get(&binding).unwrap_or(&binding),
                                            );
                                            match binding {
                                                'a' => {
                                                    call(
                                                        &mut s,
                                                        "client.input",
                                                        json!({"pane":snapshot["active_pane"],"kind":"keyboard","text":(config.prefix as char).to_string()}),
                                                    )?;
                                                }
                                                'k' => command(
                                                    &mut s, session, &snapshot, "kill", &mut mode,
                                                )?,
                                                'A' => mode = Mode::Prompt("rename ".into()),
                                                'c' => {
                                                    call(
                                                        &mut s,
                                                        "window.create",
                                                        json!({"session":session}),
                                                    )?;
                                                }
                                                'o' => {
                                                    call(
                                                        &mut s,
                                                        "window.previous",
                                                        json!({"session":session}),
                                                    )?;
                                                }
                                                'n' | 'p' => {
                                                    call(
                                                        &mut s,
                                                        "window.cycle",
                                                        json!({"session":session,"previous":binding=='p'}),
                                                    )?;
                                                }
                                                'd' => {
                                                    call(&mut s, "session.detach", json!({}))?;
                                                    STOP.store(true, Ordering::Relaxed);
                                                }
                                                'S' | 's' | '|' => {
                                                    call(
                                                        &mut s,
                                                        "pane.create",
                                                        json!({"window":snapshot["window"],"orientation":if binding=='|'{"vertical"}else{"horizontal"}}),
                                                    )?;
                                                }
                                                '[' => {
                                                    mode = Mode::Copy(history(
                                                        &mut s,
                                                        snapshot["active_pane"]
                                                            .as_str()
                                                            .ok_or_else(|| {
                                                                io::Error::other(
                                                                    "Active pane missing",
                                                                )
                                                            })?,
                                                    )?)
                                                }
                                                ']' => {
                                                    call(
                                                        &mut s,
                                                        "buffer.paste",
                                                        json!({"pane":snapshot["active_pane"]}),
                                                    )?;
                                                }
                                                'z' => {
                                                    call(
                                                        &mut s,
                                                        "pane.layout",
                                                        json!({"window":snapshot["window"],"zoom":snapshot["zoom"]!=true}),
                                                    )?;
                                                }
                                                '"' => {
                                                    mode = windows(
                                                        &mut s,
                                                        session,
                                                        &snapshot["window"],
                                                    )?
                                                }
                                                ':' => mode = Mode::Prompt(String::new()),
                                                '?' => mode = Mode::Help(0),
                                                '\t' => {
                                                    let panes = snapshot["panes"]
                                                        .as_array()
                                                        .filter(|a| !a.is_empty())
                                                        .ok_or_else(|| {
                                                            io::Error::other("Pane list empty")
                                                        })?;
                                                    let index = panes
                                                        .iter()
                                                        .position(|p| {
                                                            p["id"] == snapshot["active_pane"]
                                                        })
                                                        .unwrap_or(0);
                                                    call(
                                                        &mut s,
                                                        "pane.select",
                                                        json!({"pane":panes[(index+1)%panes.len()]["id"]}),
                                                    )?;
                                                }
                                                '0'..='9' => {
                                                    let windows = call(
                                                        &mut s,
                                                        "window.list",
                                                        json!({"session":session}),
                                                    )?;
                                                    let window = windows
                                                        .as_array()
                                                        .and_then(|a| {
                                                            a.get(binding as usize - '0' as usize)
                                                        })
                                                        .ok_or_else(|| {
                                                            io::Error::other(
                                                                "Window index unavailable",
                                                            )
                                                        })?;
                                                    call(
                                                        &mut s,
                                                        "window.select",
                                                        json!({"window":window["id"]}),
                                                    )?;
                                                }
                                                _ => {
                                                    return Err(io::Error::other(
                                                        "Unsupported prefix key; ? opens help",
                                                    ));
                                                }
                                            }
                                        }
                                        refresh = true;
                                    } else if matches!(&key,copy::Key::Char(c)if *c as u32==config.prefix as u32)
                                    {
                                        plain(&mut s, &snapshot, &mut pending)?;
                                        prefix = true;
                                    } else {
                                        pending.push_str(&key.bytes());
                                    }
                                }
                            }
                            Ok(())
                        })();
                        if let Err(e) = result {
                            status = e.to_string();
                            if let Mode::Copy(c) = &mut mode {
                                c.message = status.clone();
                            }
                        }
                        if STOP.load(Ordering::Relaxed) {
                            break;
                        }
                        if refresh {
                            snapshot = call(&mut s, "client.render", json!({}))?;
                        }
                    }
                    if !pending.is_empty() {
                        if let Err(e) = plain(&mut s, &snapshot, &mut pending) {
                            status = e.to_string();
                        }
                    }
                }
            }
            if STOP.load(Ordering::Relaxed) {
                break;
            }
        }
        if STOP.load(Ordering::Relaxed) {
            break;
        }
        if local_image
            .as_ref()
            .is_some_and(|pending| !matches!(mode, Mode::Live) || !pending.current(&snapshot))
        {
            local_image = None;
        }
        if let Some(result) = local_image
            .as_ref()
            .and_then(|pending| pending.poll(&mut s))
        {
            status = match result {
                Ok(_) => "PNG attached to agent draft; not submitted".into(),
                Err(error) => error.to_string(),
            };
            local_image = None;
            dirty = true;
        }
        if let Mode::Copy(copy) = &mut mode {
            if let Some((row, col, at, direction)) = copy_drag.as_mut() {
                if at.elapsed() >= Duration::from_millis(35) {
                    if (*row == 0 && direction.is_lt())
                        || (*row >= (size.0 as usize).saturating_sub(1) && direction.is_gt())
                    {
                        dirty |= copy.drag_scroll(*row, *col, size.0 as usize);
                    }
                    *at = Instant::now();
                }
            }
        } else {
            copy_drag = None;
        }
        let new_screen_size = terminal_dimensions();
        if new_screen_size != screen_size {
            copy_drag = None;
            screen_size = new_screen_size;
            CLEAR.store(true, Ordering::Relaxed);
            dirty = true;
        }
        let newsize = dimensions(limits);
        if newsize != size {
            size = newsize;
            call(
                &mut s,
                "client.resize",
                json!({"rows":size.0,"cols":size.1}),
            )?;
            dirty = true;
        }
        if primary_paste
            .as_ref()
            .is_some_and(|request| snapshot["active_pane"].as_str() != Some(request.pane.as_str()))
        {
            primary_paste = None;
        }
        if primary_paste
            .as_ref()
            .is_some_and(|request| Instant::now() >= request.deadline)
        {
            let mut request = primary_paste.take().unwrap();
            match request.phase {
                PrimaryPhase::Negotiating => {
                    request_primary(true)?;
                    request.phase = PrimaryPhase::Legacy;
                    request.deadline = Instant::now() + Duration::from_millis(400);
                    primary_paste = Some(request);
                }
                PrimaryPhase::WaitingForDesktop => {
                    status = "Desktop PRIMARY read timed out".into();
                    dirty = true;
                }
                PrimaryPhase::Legacy => {
                    if let Err(e) = call(&mut s, "buffer.paste", json!({"pane":request.pane})) {
                        status = e.to_string();
                    }
                    dirty = true;
                }
            }
        }
        if output_ready || rendered.elapsed() >= refresh::interval(input_at.elapsed()) {
            if matches!(mode, Mode::Live) {
                // Navigation can already have replaced the frame with an idle
                // live shell. Observe it before a revision-only poll skips it.
                observe_running_window(&snapshot, &mut running_windows);
                let fresh = match call(
                    &mut s,
                    "client.render",
                    json!({"revision":snapshot["revision"]}),
                ) {
                    Ok(frame) => frame,
                    Err(error) => {
                        // Another attached client may have retired the final
                        // ended pane. Confirm session removal before treating a
                        // missing attachment as a clean exit.
                        let removed = serde_json::from_str::<Value>(&error.to_string())
                            .is_ok_and(|e| e["code"] == "NOT_ATTACHED" || e["code"] == "STALE_ID")
                            && call(&mut s, "session.list", json!({}))?
                                .as_array()
                                .is_some_and(|rows| !rows.iter().any(|row| row["id"] == session));
                        if removed {
                            break;
                        }
                        return Err(error);
                    }
                };
                // The revision counts changes in every session of the daemon;
                // redraw only when this view's content changed, or a client
                // nested in a RUWAC terminal redraws itself in a loop.
                let changed = accept_render_frame(&mut snapshot, fresh);
                relay_clipboard(
                    &mut s,
                    &snapshot,
                    &mut clipboard_seen,
                    input_at.elapsed() < Duration::from_secs(2),
                );
                if changed {
                    let ended = panes_ended(&snapshot["panes"]);
                    let completed = ended
                        && snapshot["window"]
                            .as_str()
                            .is_some_and(|id| running_windows.remove(id));
                    if completed || (keep_ended && ended) {
                        if viewer {
                            break;
                        }
                        let pinned = window
                            .is_some_and(|window| snapshot["window"].as_str() == Some(window));
                        let panes = match call(&mut s, "pane.list", json!({"session":session})) {
                            Ok(panes) => panes,
                            Err(error) => {
                                // A second view can remove the same completed
                                // session between rendering and reading panes.
                                let removed = serde_json::from_str::<Value>(&error.to_string())
                                    .is_ok_and(|e| e["code"] == "STALE_ID")
                                    && call(&mut s, "session.list", json!({}))?
                                        .as_array()
                                        .is_some_and(|rows| {
                                            !rows.iter().any(|row| row["id"] == session)
                                        });
                                if removed {
                                    break;
                                }
                                return Err(error);
                            }
                        };
                        let live = panes
                            .as_array()
                            .and_then(|p| p.iter().find(|p| p["ended"] != true))
                            .cloned();
                        if keep_ended && panes_ended(&panes) {
                            draw_mode(&mut mode, &snapshot, size, &status, &config, &mut draw_cache)?;
                            return finish_desktop_terminal(&mut s);
                        }
                        if completed {
                            if !pinned {
                                if let Some(live) = &live {
                                    call(&mut s, "window.select", json!({"window":live["window"]}))?;
                                    call(&mut s, "pane.select", json!({"pane":live["id"]}))?;
                                }
                            }
                            // Normal shell exit removes this completed window, even
                            // when it is the last one. History that was already ended
                            // when attached remains explicit history until -wipe.
                            for pane in snapshot["panes"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .filter(|p| p["ended"] == true && p["restored"] != true)
                                .filter_map(|p| p["id"].as_str())
                            {
                                if let Err(error) =
                                    call(&mut s, "pane.close", json!({"pane":pane,"if_ended":true}))
                                {
                                    let stale = serde_json::from_str::<Value>(&error.to_string())
                                        .is_ok_and(|e| e["code"] == "STALE_ID");
                                    if !stale {
                                        return Err(error);
                                    }
                                }
                            }
                            if pinned || live.is_none() {
                                break;
                            }
                            snapshot = call(&mut s, "client.render", json!({}))?;
                        }
                    }
                    observe_running_window(&snapshot, &mut running_windows);
                    dirty = true;
                }
            }
            rendered = Instant::now();
        }
        if matches!(mode, Mode::Live) && commands_refreshed.elapsed() >= Duration::from_millis(500)
        {
            dirty |= labels.refresh(&mut snapshot, |m, p| call(&mut s, m, p));
            commands_refreshed = Instant::now();
        }
        if dirty {
            draw_mode(
                &mut mode,
                &snapshot,
                size,
                &status,
                &config,
                &mut draw_cache,
            )?;
        }
    }
    let _ = call(&mut s, "session.detach", json!({}));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn output_wakes_do_not_postpone_pending_escape_decoding() {
        let mut decoder = Decoder::default();
        assert!(decoder.feed(b"\x1b").is_empty());
        assert!(expired_input(&mut decoder, Duration::from_millis(39)).is_empty());
        assert_eq!(
            expired_input(&mut decoder, Duration::from_millis(41)),
            vec![Input::Keyboard(vec![27])]
        );
    }
    #[test]
    fn incremental_rows_compare_text_and_every_cell_attribute() {
        let mut cache = DrawCache::default();
        let row = json!([["x",false,1,2,false,false,{"italic":true}]]);
        assert!(cache.changed("pane", 0, &row, &[]));
        assert!(!cache.changed("pane", 0, &row, &[]));
        let mut newer = row.clone();
        newer[0][0] = json!("y");
        assert!(cache.changed("pane", 0, &newer, &[]));
        newer[0][6]["italic"] = json!(false);
        assert!(cache.changed("pane", 0, &newer, &[]));
        assert!(!cache.changed("pane", 0, &newer, &[]));
    }
    #[test]
    fn incremental_rows_reset_for_geometry_modes_and_explicit_clear() {
        let mut cache = DrawCache::default();
        let mut frame = json!({"session":"session","window":"window","panes":[{"id":"pane","rect":{"x":0,"y":0,"cols":80,"rows":23},"grid":{"cols":80,"rows":23}}]});
        let row = json!([["x", false]]);
        assert!(cache.begin(&frame, (24, 80), false));
        assert!(cache.changed("pane", 0, &row, &[]));
        assert!(!cache.begin(&frame, (24, 80), false));
        assert!(!cache.changed("pane", 0, &row, &[]));
        frame["panes"][0]["rect"]["x"] = json!(1);
        assert!(cache.begin(&frame, (24, 80), false));
        assert!(cache.changed("pane", 0, &row, &[]));
        assert!(cache.begin(&frame, (24, 80), true));
        assert!(cache.changed("pane", 0, &row, &[]));
        cache.clear(); // Copy/help/chooser paints must not survive into live mode.
        assert!(cache.begin(&frame, (24, 80), false));
        assert!(cache.changed("pane", 0, &row, &[]));
    }
    #[test]
    fn live_paint_refreshes_a_link_when_its_target_changes() {
        let mut frame = json!({
            "session":"session", "window":"window", "active_pane":"pane",
            "panes":[{"id":"pane", "rect":{"x":0,"y":0,"cols":1,"rows":1},
                "grid":{"cols":1,"rows":1,"cells":[[["x",false,1,2,false,false,{}]]],
                        "links":[[0,0,1,"file:///original.txt"]]}}]
        });
        let mut cache = DrawCache::default();
        let initial = live_output(&frame, "", &mut cache, (3, 80), false);
        assert!(initial.contains("\x1b]8;;file:///original.txt\x07"));
        assert!(initial.contains("\x1b]8;;\x07"));
        assert!(live_output(&frame, "", &mut cache, (3, 80), false).is_empty());

        frame["panes"][0]["grid"]["links"][0][3] = json!("file:///updated.txt");
        let update = live_output(&frame, "", &mut cache, (3, 80), false);
        assert!(update.contains("\x1b]8;;file:///updated.txt\x07"));
        assert!(update.contains("\x1b]8;;\x07"));

        frame["panes"][0]["grid"]["links"][0][3] = json!("javascript:invalid");
        let plain = live_output(&frame, "", &mut cache, (3, 80), false);
        assert!(plain.contains('x'));
        assert!(!plain.contains("\x1b]8;;"));
    }

    #[test]
    fn live_paint_reuses_chrome_until_its_content_or_geometry_changes() {
        let mut frame = json!({
            "session":"session", "window":"window", "session_name":"test", "active_pane":"left",
            "panes":[
                {"id":"left", "rect":{"x":0,"y":0,"cols":1,"rows":1},
                 "grid":{"cols":1,"rows":1,"cursor":{"visible":true,"row":0,"col":0},
                         "cells":[[["a",false,1,2,false,false,{}]]]}},
                {"id":"right", "rect":{"x":2,"y":0,"cols":1,"rows":1},
                 "grid":{"cols":1,"rows":1,"cells":[[["b",false,1,2,false,false,{}]]]}}
            ]
        });
        let mut cache = DrawCache::default();
        let initial = live_output(&frame, "", &mut cache, (3, 80), false);
        assert!(initial.contains("│"));
        assert!(initial.contains("\x1b]2;RUWAC"));
        assert!(initial.contains("\x1b[?1002h"));
        assert!(initial.contains(STATUS_STYLE));
        assert!(live_output(&frame, "", &mut cache, (3, 80), false).is_empty());

        frame["panes"][0]["grid"]["cells"][0][0][0] = json!("z");
        let text_change = live_output(&frame, "", &mut cache, (3, 80), false);
        assert!(text_change.contains('z'));
        assert!(text_change.ends_with("\x1b[1;1H\x1b[?25h"));
        assert!(!text_change.contains('│'));
        assert!(!text_change.contains(STATUS_STYLE));
        assert!(!text_change.contains("\x1b]2;"));
        assert!(!text_change.contains("\x1b[?1002h"));

        frame["panes"][0]["grid"]["mouse"] = json!(true);
        let mouse_change = live_output(&frame, "", &mut cache, (3, 80), false);
        assert!(mouse_change.contains("\x1b[?1002l\x1b[?1003l\x1b[?1000h"));
        assert!(!mouse_change.contains(STATUS_STYLE));
        assert!(live_output(&frame, "Copied", &mut cache, (3, 80), false).contains("Copied"));
        frame["panes"][0]["grid"]["cursor"]["visible"] = json!(false);
        assert_eq!(
            live_output(&frame, "Copied", &mut cache, (3, 80), false),
            "\x1b[?25l"
        );

        cache.clear();
        assert!(live_output(&frame, "Copied", &mut cache, (3, 80), false).contains('│'));
        assert!(live_output(&frame, "Copied", &mut cache, (3, 80), true).contains("\x1b[H\x1b[2J"));
    }
    #[test]
    fn desktop_selection_answers_decode_and_base64_round_trips() {
        for text in ["", "a", "ab", "abc", "Že界\n tail"] {
            let encoded = base64_encode(text.as_bytes());
            assert_eq!(base64_decode(encoded.as_bytes()).unwrap(), text.as_bytes());
        }
        assert_eq!(base64_encode(b"hi"), "aGk=");
        let mut d = Decoder::default();
        assert_eq!(
            d.feed(b"\x1b]52;p;aGk=\x07x"),
            vec![
                Input::Selection("hi".into()),
                Input::Keyboard(b"x".to_vec())
            ]
        );
        // Large answers arrive in pieces and exceed the ordinary OSC bound.
        let text = "y".repeat(100_000);
        let answer = format!("\x1b]52;p;{}\x1b\\", base64_encode(text.as_bytes()));
        let (head, tail) = answer.as_bytes().split_at(30_000);
        assert!(d.feed(head).is_empty());
        assert_eq!(d.feed(tail), vec![Input::Selection(text)]);
        assert!(d.feed(b"\x1b]52;p;!!\x07").is_empty());
        assert!(d.feed(b"\x1b]52;r;").is_empty());
        assert_eq!(
            d.feed(b"!\x07\x1b]52;r;aGk=\x07\x1b]52;r;\x07"),
            vec![
                Input::PrimaryPending,
                Input::PrimaryReply("hi".into()),
                Input::PrimaryReply(String::new()),
            ]
        );
        assert!(d.feed(b"\x1b]52;r;AA==\x07").is_empty());
    }
    #[test]
    fn unrelated_revision_is_acknowledged_without_repeated_full_frames() {
        let mut snapshot = json!({"revision":1,"panes":[{"id":"p","grid":{"cells":[["x"]]}}]});
        let mut server = snapshot.clone();
        server["revision"] = json!(2);
        snapshot["_commands"] = json!({"window_generated":"sleep"});
        let mut full_frames = 0;
        let mut redraws = 0;
        for _ in 0..120 {
            let fresh = if snapshot["revision"] == server["revision"] {
                json!({"revision":server["revision"],"unchanged":true})
            } else {
                full_frames += 1;
                server.clone()
            };
            redraws += usize::from(accept_render_frame(&mut snapshot, fresh));
        }
        assert_eq!(
            full_frames, 1,
            "unrelated output must not force full snapshots forever"
        );
        assert_eq!(redraws, 0, "an identical visible screen must not repaint");
        assert_eq!(snapshot["revision"], 2);
        assert_eq!(snapshot["_commands"]["window_generated"], "sleep");
        assert_eq!(snapshot["panes"][0]["grid"]["cells"][0][0], "x");

        server["revision"] = json!(3);
        server["panes"][0]["grid"]["cells"][0][0] = json!("y");
        assert!(accept_render_frame(&mut snapshot, server));
        assert_eq!(snapshot["panes"][0]["grid"]["cells"][0][0], "y");
    }
    #[test]
    fn unchanged_render_acknowledges_new_revision_and_preserves_the_view() {
        let original = json!({"revision":1,"panes":[{"id":"p","grid":{"cells":[["x"]]}}],"_commands":{"w":"sleep"}});
        let mut snapshot = original.clone();
        for fresh in [
            json!({"unchanged":true,"revision":4}),
            json!({"unchanged":true,"revision":3}),
            json!({"unchanged":true}),
        ] {
            assert!(!accept_render_frame(&mut snapshot, fresh));
            assert_eq!(snapshot["revision"], 4);
        }
        snapshot["revision"] = original["revision"].clone();
        assert_eq!(snapshot, original);
    }
    #[test]
    fn alt_digit_selects_windows_by_status_bar_number() {
        assert_eq!(alt_digit(&copy::Key::Sequence("\x1b1".into())), Some(1));
        assert_eq!(alt_digit(&copy::Key::Sequence("\x1b0".into())), Some(0));
        assert_eq!(alt_digit(&copy::Key::Sequence("\x1ba".into())), None);
        assert_eq!(alt_digit(&copy::Key::Sequence("\x1b[A".into())), None);
        assert_eq!(alt_digit(&copy::Key::Char('1')), None);
    }
    #[test]
    fn frames_differing_only_in_revision_are_the_same() {
        let a = json!({"revision":1,"panes":[{"id":"p","grid":{"cells":[["x"]]}}]});
        let mut b = a.clone();
        b["revision"] = json!(9);
        assert!(same_frame(&a, &b));
        b["panes"][0]["grid"]["cells"][0][0] = json!("y");
        assert!(!same_frame(&a, &b));
        assert!(!same_frame(&a, &json!({"unchanged":true})));
    }
    #[test]
    fn mouse_reports_follow_the_active_program() {
        let frame = |active: &str| {
            json!({"active_pane":active,"panes":[
                {"id":"pane_shell","grid":{"mouse":false}},
                {"id":"pane_htop","grid":{"mouse":true}}
            ]})
        };
        assert!(
            mouse_wanted(&frame("pane_shell")),
            "client handles wheel and drag for shells"
        );
        assert!(mouse_wanted(&frame("pane_htop")));
        assert!(!mouse_wanted(&json!({})));
    }
    #[test]
    fn mouse_reports_route_to_the_pane_under_the_pointer() {
        let frame = json!({"active_pane":"pane_top","panes":[
            {"id":"pane_top","rect":{"x":0,"y":0,"cols":80,"rows":10},"grid":{"mouse":false}},
            {"id":"pane_btm","rect":{"x":0,"y":11,"cols":80,"rows":12},
             "grid":{"mouse":true,"mouse_motion":true}}
        ]});
        // Screen row 13 is row 2 of the lower pane.
        let (pane, event, wants) = route_mouse(&frame, b"\x1b[<0;5;13M").unwrap();
        assert_eq!(pane, "pane_btm");
        assert_eq!(event, json!({"button":0,"x":5,"y":2,"release":false}));
        assert!(wants);
        let (pane, event, wants) = route_mouse(&frame, b"\x1b[<64;1;1M").unwrap();
        assert_eq!((pane.as_str(), wants), ("pane_top", false));
        assert_eq!(event["button"], 64);
        assert!(
            route_mouse(&frame, b"\x1b[<0;5;11M").is_none(),
            "divider row"
        );
        let mut active = frame.clone();
        active["active_pane"] = json!("pane_btm");
        assert_eq!(mouse_request(&active), Some(1003));
        assert_eq!(
            mouse_request(&frame),
            Some(1002),
            "shells: client scrollback and selection"
        );
    }
    #[test]
    fn fragmented_input_and_replies() {
        let mut d = Decoder::default();
        assert_eq!(
            d.feed(b"EARLY\x1b[?"),
            vec![Input::Keyboard(b"EARLY".to_vec())]
        );
        assert_eq!(d.feed(b"1;2cLATE"), vec![Input::Keyboard(b"LATE".to_vec())]);
        assert!(d.feed(&[0xc5]).is_empty());
        assert_eq!(
            d.feed(&[0xbe]),
            vec![Input::Keyboard("ž".as_bytes().to_vec())]
        );
        assert!(d.feed(b"\x1b[<0;").is_empty());
        assert_eq!(
            d.feed(b"1;2M"),
            vec![Input::Mouse(b"\x1b[<0;1;2M".to_vec())]
        );
    }
    #[test]
    fn oversized_paste_drained() {
        let mut d = Decoder::default();
        let mut b = b"\x1b[200~".to_vec();
        b.extend(vec![b'x'; MAX_TEXT + 6]);
        assert_eq!(d.feed(&b), vec![Input::Rejected("paste exceeds 256 KiB")]);
        assert!(d.feed(b"\x01d").is_empty());
        assert_eq!(
            d.feed(b"\x1b[201~OK"),
            vec![Input::Keyboard(b"OK".to_vec())]
        );
    }
    #[test]
    fn desktop_control_frames_never_reach_program_input() {
        for (frame, event) in [
            (sizing_controls::OPEN, Input::SizingMenu),
            (desktop_controls::SELECT_TEXT, Input::SelectText),
        ] {
            for split in 1..frame.len() {
                let mut decoder = Decoder::default();
                assert!(decoder.feed(&frame[..split]).is_empty());
                assert_eq!(
                    decoder.feed(&frame[split..]).as_slice(),
                    std::slice::from_ref(&event),
                );
            }
        }

        let frame = desktop_controls::SELECT_TEXT;
        let mut decoder = Decoder::default();
        let malformed = [desktop_controls::OSC, &[b'x'; 4096]].concat();
        assert!(decoder.feed(&malformed).is_empty());
        assert_eq!(decoder.feed(b"\x07normal"), vec![Input::Keyboard(b"normal".to_vec())]);
        assert_eq!(
            decoder.feed(&[b"\x1b[200~", frame, b"\x1b[201~"].concat()),
            vec![Input::Paste(frame.to_vec())]
        );
    }

    #[test]
    fn paste_not_prefix() {
        let mut d = Decoder::default();
        assert!(d.feed(b"\x1b[200~a\x01d").is_empty());
        assert_eq!(d.feed(b"\x1b[201~"), vec![Input::Paste(b"a\x01d".to_vec())]);
        assert_eq!(
            d.feed(b"\x1b]11;rgb:ffff/0000/0000\x07x"),
            vec![Input::Keyboard(b"x".to_vec())]
        );
    }
}

#[cfg(test)]
mod display_identity_tests {
    use super::*;
    #[test]
    fn split_lines_use_only_unoccupied_reserved_cells() {
        let mut frame = json!({"panes":[{"rect":{"x":0,"y":0,"cols":39,"rows":23}},{"rect":{"x":40,"y":0,"cols":40,"rows":23}}]});
        let lines = divider_cells(&frame);
        assert_eq!(lines.len(), 23);
        assert!(
            lines
                .iter()
                .all(|(&(row, col), &direction)| row < 23 && col == 39 && direction == 1)
        );
        // An older engine has no spare cell; never overwrite application text.
        frame["panes"][0]["rect"]["cols"] = json!(40);
        assert!(divider_cells(&frame).is_empty());
        frame = json!({"panes":[{"rect":{"x":0,"y":0,"cols":80,"rows":11}},{"rect":{"x":0,"y":12,"cols":80,"rows":11}}]});
        assert_eq!(divider_cells(&frame).len(), 80);
    }
    #[test]
    fn long_unicode_window_labels_have_exact_visible_click_ranges() {
        let rows:Vec<_>=(0..18).map(|n|json!({"index":n,"id":format!("window-{n}"),"name":"界é👩‍💻-long-window-label".repeat(8)})).collect();
        for active in [0, 7, 17] {
            let v = json!({"session_name":"long session title".repeat(8),"name":"active title".repeat(8),"window_index":active,"window":format!("window-{active}"),"windows":rows,"rows":40,"cols":120});
            for columns in [20, 37, 80, 240] {
                let layout = status_layout(
                    &v,
                    (40, columns),
                    "prefix · an arbitrarily long diagnostic "
                        .repeat(12)
                        .as_str(),
                );
                assert!(copy::width(&layout.text) <= columns as usize);
                assert!(
                    layout
                        .hits
                        .iter()
                        .any(|(_, _, id)| id == &format!("window-{active}")),
                    "active window must stay visible: {}",
                    layout.text
                );
                for (left, right, id) in &layout.hits {
                    assert!(left < right && *right <= columns as usize);
                    for col in *left..*right {
                        assert_eq!(
                            status_window_at(
                                &v,
                                (40, columns),
                                "prefix · an arbitrarily long diagnostic "
                                    .repeat(12)
                                    .as_str(),
                                col
                            )
                            .as_deref(),
                            Some(id.as_str())
                        );
                    }
                }
                assert!(status_window_at(&v, (40, columns), "", columns as usize).is_none());
            }
        }
    }
    #[test]
    fn colors_preserve_native_ansi_bright_indexed_and_rgb_semantics() {
        assert_eq!(sgr(&json!(1), true), "31");
        assert_eq!(sgr(&json!(9), true), "91");
        assert_eq!(sgr(&json!(1), false), "41");
        assert_eq!(sgr(&json!(9), false), "101");
        assert_eq!(sgr(&json!(123), true), "38;5;123");
        assert_eq!(sgr(&json!([1, 2, 3]), true), "38;2;1;2;3");
        assert_eq!(sgr(&json!(256), true), "39");
        assert_eq!(sgr(&json!(257), false), "49");
        assert_eq!(sgr(&json!(260), true), "38;5;1");
    }
    #[test]
    fn a_replaced_program_file_is_recognized_as_an_installed_update() {
        assert!(replaced_on_disk(Some("/usr/bin/ruwac (deleted)".into())));
        assert!(!replaced_on_disk(Some("/usr/bin/ruwac".into())));
        assert!(!replaced_on_disk(None));
    }
    #[test]
    fn status_names_the_sizing_role_of_this_connection() {
        let base = json!({"session_name":"s","window_index":0,"window":"a","name":"shell","rows":25,"cols":90,"windows":[{"id":"a","name":"shell","index":0}]});
        let mut controller = base.clone();
        controller["size_role"] = json!("size_controller");
        assert!(status_line(&controller, (26, 90), "").starts_with("Controller 90×25 · RUWAC s"));
        let mut viewer = base.clone();
        viewer["size_role"] = json!("viewer");
        assert!(status_line(&viewer, (26, 90), "").starts_with("Viewer 90×25 · RUWAC s"));
        for legacy in [json!("legacy"), Value::Null] {
            let mut v = base.clone();
            v["size_role"] = legacy;
            assert!(status_line(&v, (26, 90), "").starts_with("RUWAC s"));
        }
    }
    #[test]
    fn selected_window_identity_and_shared_size_remain_visible_and_safe() {
        let v = json!({"session_name":"d\u{1b}\u{7}","window_index":1,"window":"b","name":"editor","rows":23,"cols":80,"windows":[{"id":"a","name":"shell","index":0},{"id":"b","name":"editor","index":1}]});
        let line = status_line(&v, (30, 160), "");
        assert!(line.starts_with("RUWAC d · 1:editor"));
        assert!(line.contains("1:editor*"));
        assert!(line.contains("shared PTY 80×23"));
        assert!(!window_identity(&v).contains('\u{1b}'));
        assert!(!window_identity(&v).contains('\u{7}'));
        assert!(
            status_line(&v, (23, 80), "Window choice cancelled")
                .contains("Window choice cancelled")
        );
        let mut renamed = v.clone();
        renamed["name"] = json!("Unicode ž ; $HOME");
        assert!(
            status_line(&renamed, (23, 80), "^A · Window choice cancelled")
                .contains("Window choice cancelled")
        );
    }
}

#[cfg(test)]
mod modified_navigation_tests {
    use super::*;

    #[test]
    fn fragmented_shift_left_survives_tui_decode_and_key_split() {
        let sequence = b"\x1b[1;2D";
        for split in 1..sequence.len() {
            let mut decoder = Decoder::default();
            assert!(decoder.feed(&sequence[..split]).is_empty());
            let events = decoder.feed(&sequence[split..]);
            assert_eq!(events, vec![Input::Keyboard(sequence.to_vec())]);
            let keys = copy::keys(std::str::from_utf8(sequence).unwrap());
            assert_eq!(keys.len(), 1);
            assert_eq!(keys[0].bytes().as_bytes(), sequence);
        }
    }
}

#[cfg(test)]
mod legacy_history_tests {
    use super::*;
    #[test]
    fn legacy_single_row_keeps_unicode_wrap_and_rejects_controls() {
        let row = history_rows(&json!({"text":"界e\u{301} ","wrapped":[true]}), true).unwrap();
        assert_eq!(row[0].text, "界e\u{301} ");
        assert!(row[0].wrapped);
        assert!(history_rows(&json!({"text":"a\nb\n","wrapped":[false]}), true).is_err());
        assert!(history_rows(&json!({"text":"a","wrapped":[false]}), true).is_err());
        assert!(history_rows(&json!({"text":"a\n","wrapped":[false,false]}), true).is_err());
    }
    #[test]
    fn canonical_history_ignores_invalid_styles_without_changing_text() {
        let rows = history_rows(
            &json!({"rows":[{
                "text":"é-red", "wrapped":false,
                "styles":[[0,["",false,[1,2],257,false,false,{}]],
                    [1,["",false,1,257,false,false,{}]],
                    [2,["",false,1,257,false,false,{"underline_color":[1,"x",3]}]],
                    [3,["",false,1,257,false,false,{}]]]
            }]}),
            false,
        )
        .unwrap();
        assert_eq!(rows[0].text, "é-red");
        assert_eq!(rows[0].styles.len(), 1);
        assert_eq!(rows[0].styles[0].0, 3);
        assert!(rows[0].styles[0].1[0].contains(";31;"));
    }
    fn legacy_copy(changed: bool, denied: bool) -> io::Result<copy::Copy> {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || {
            let mut zeros = 0;
            while let Ok(q) = ruwac_protocol::read_frame(&mut server) {
                let result = match q["method"].as_str().unwrap() {
                    "pane.history.freeze" => {
                        write_frame(&mut server,&json!({"version":0,"id":q["id"],"error":{"code":if denied {"DENIED"}else{"METHOD_NOT_FOUND"},"message":"test"}})).unwrap();
                        continue;
                    }
                    "client.render" => json!({"session":"session_test","session_name":"test"}),
                    "pane.list" => json!([{"id":"pane_test","cols":80}]),
                    "pane.history" => {
                        assert_eq!(q["params"]["lines"], 1);
                        let offset = q["params"]["offset"].as_u64().unwrap();
                        if offset == 0 {
                            zeros += 1;
                        }
                        json!({"epoch":if changed && zeros==3 {2}else{1},"total_lines":3,"next_offset":offset+1,
                            "text":match offset {0=>"first\n",1=>"界e\u{301}",_=>"last\n"},"wrapped":[offset==1]})
                    }
                    other => panic!("Unexpected legacy call: {other}"),
                };
                write_frame(
                    &mut server,
                    &json!({"version":0,"id":q["id"],"result":result}),
                )
                .unwrap();
            }
        });
        let mut client = Connection::new(client);
        let result = history(&mut client, "pane_test");
        drop(client);
        worker.join().unwrap();
        result
    }
    #[test]
    fn old_daemon_copy_works_without_freeze_or_canonical_rows() {
        let copied = legacy_copy(false, false).unwrap();
        assert_eq!(copied.lines.len(), 3);
        assert_eq!(copied.lines[1].text, "界e\u{301}");
        assert!(copied.lines[1].wrapped);
        assert!(copied.message.contains("Legacy daemon"));
    }
    #[test]
    fn legacy_copy_rejects_output_race_and_never_falls_back_after_denial() {
        assert!(legacy_copy(true, false).is_err());
        assert!(
            legacy_copy(false, true)
                .err()
                .unwrap()
                .to_string()
                .contains("DENIED")
        );
    }
}
