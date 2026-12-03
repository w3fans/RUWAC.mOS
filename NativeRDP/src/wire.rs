//! A private framed connection between the Mac view and one RDP worker process.
use super::{Command, Connection, Profile, SensitiveText};
use crate::cliprdr::{self, Event, Format};
use ironrdp::pdu::input::{
    MousePdu,
    fast_path::{FastPathInputEvent, KeyboardFlags},
    mouse::PointerFlags,
};
use ironrdp_cliprdr::pdu::ClipboardFormatId;
use serde::Deserialize;
use serde_json::json;
use std::{
    io::{self, BufReader, BufWriter, Read, Write},
    sync::{atomic::Ordering, mpsc},
    time::{Duration, Instant},
};

const JSON: u8 = 0;
const TEXT: u8 = 1;
const PNG: u8 = 2;
const FRAME: u8 = 16;
const MAX_INPUT: usize = 16 * 1024 * 1024;
const TICK: Duration = Duration::from_millis(33);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Configuration {
    host: String,
    port: u16,
    username: String,
    domain: String,
    password: String,
    trust: Option<String>,
    reconnect: bool,
    clipboard: bool,
    clipboard_policy: Option<ClipboardPolicy>,
    width: u16,
    height: u16,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Input {
    Key { scan: u8, extended: bool, down: bool },
    Pointer { x: u16, y: u16, action: String, amount: Option<i16> },
    Resize { width: u16, height: u16, scale: u32 },
    Focus { active: bool },
    ReleaseKeys { keys: Vec<Key> },
    ReleasePointer { x: u16, y: u16, action: String },
    ClearClipboard,
    ClipboardSend,
    ClipboardReceive,
    ClipboardSuspend,
    SecurityKeys,
    Assist { text: String, generation: u64, x: u16, y: u16 },
    AssistClick { generation: u64, x: u16, y: u16 },
    CancelAssist,
    Close,
}

#[derive(Deserialize)]
struct Key {
    scan: u8,
    extended: bool,
}

fn read_packet(input: &mut impl Read, maximum: usize) -> io::Result<(u8, Vec<u8>)> {
    let mut length = [0; 4];
    input.read_exact(&mut length)?;
    let length = u32::from_be_bytes(length) as usize;
    if !(1..=maximum + 1).contains(&length) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut kind = [0];
    input.read_exact(&mut kind)?;
    let mut body = vec![0; length - 1];
    input.read_exact(&mut body)?;
    Ok((kind[0], body))
}

fn packet(output: &mut impl Write, kind: u8, parts: &[&[u8]]) -> io::Result<()> {
    let length = u32::try_from(1 + parts.iter().map(|p| p.len()).sum::<usize>()).map_err(io::Error::other)?;
    output.write_all(&length.to_be_bytes())?;
    output.write_all(&[kind])?;
    for part in parts {
        output.write_all(part)?;
    }
    output.flush()
}

fn json_packet(output: &mut impl Write, value: serde_json::Value) -> io::Result<()> {
    packet(output, JSON, &[&serde_json::to_vec(&value).map_err(io::Error::other)?])
}

fn keyboard(scan: u8, extended: bool, down: bool) -> FastPathInputEvent {
    let mut flags = KeyboardFlags::empty();
    flags.set(KeyboardFlags::EXTENDED, extended);
    flags.set(KeyboardFlags::RELEASE, !down);
    FastPathInputEvent::KeyboardEvent(flags, scan)
}

fn pointer(x: u16, y: u16, action: &str, amount: Option<i16>) -> Option<FastPathInputEvent> {
    let wheel = amount.unwrap_or(0).clamp(-256, 255);
    let flags = match action {
        "move" => PointerFlags::MOVE,
        "left_down" => PointerFlags::LEFT_BUTTON | PointerFlags::DOWN,
        "left_up" => PointerFlags::LEFT_BUTTON,
        "right_down" => PointerFlags::RIGHT_BUTTON | PointerFlags::DOWN,
        "right_up" => PointerFlags::RIGHT_BUTTON,
        "middle_down" => PointerFlags::MIDDLE_BUTTON_OR_WHEEL | PointerFlags::DOWN,
        "middle_up" => PointerFlags::MIDDLE_BUTTON_OR_WHEEL,
        "wheel" => PointerFlags::VERTICAL_WHEEL,
        "horizontal_wheel" => PointerFlags::HORIZONTAL_WHEEL,
        _ => return None,
    };
    Some(FastPathInputEvent::MouseEvent(MousePdu {
        flags, x_position: x, y_position: y, number_of_wheel_rotation_units: wheel,
    }))
}

#[derive(Clone, Copy, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum ClipboardPolicy {
    #[default]
    Off,
    Manual,
    Send,
    Receive,
    Bidirectional,
}

impl ClipboardPolicy {
    fn auto_send(self) -> bool { matches!(self, Self::Send | Self::Bidirectional) }
    fn auto_receive(self) -> bool { matches!(self, Self::Receive | Self::Bidirectional) }
}

#[derive(Default)]
struct Clipboard {
    policy: ClipboardPolicy,
    active: bool,
    manual_send_until: Option<Instant>,
    manual_offer: bool,
    manual_receive: bool,
    ready: bool,
    epoch: u64,
    local: Option<(Format, Vec<u8>)>,
    pending: Option<(u64, u64, Format, Instant, bool)>,
    offer: Option<(u64, ClipboardFormatId, Format)>,
    disabled: bool,
}

impl Clipboard {
    fn advertise(&self, connection: &Connection) {
        if !self.ready || self.disabled || !(self.manual_offer || self.active && self.policy.auto_send()) { return; }
        let kind = self.local.as_ref().map(|(kind, _)| *kind);
        let formats = cliprdr::formats(kind == Some(Format::Text), kind == Some(Format::Png));
        let _ = connection.queue(Command::Copy(formats));
    }

    fn event(&mut self, event: Event, connection: &Connection, output: &mut impl Write) -> io::Result<()> {
        match event {
            Event::Initialize | Event::Ready => { self.ready = true; self.advertise(connection); }
            Event::Reset => {
                self.ready = false; self.pending = None; self.offer = None; self.disabled = false;
                self.manual_send_until = None; self.manual_offer = false; self.manual_receive = false;
            }
            Event::Offer { generation, selected, .. } => {
                self.offer = selected.map(|(id, kind)| (generation, id, kind));
                self.request(connection);
            }
            Event::Request(id) => {
                let data = if !self.disabled && (self.manual_offer || self.active && self.policy.auto_send()) {
                    self.local.as_ref().and_then(|(kind, bytes)| {
                        let wire = match *kind {
                            Format::Png if id == Format::Dib.id() => Format::Dib,
                            Format::Png if id == Format::DibV5.id() => Format::DibV5,
                            Format::Png if id == cliprdr::PNG_ID || id == cliprdr::MIME_PNG_ID => Format::Png,
                            Format::Text if id == Format::Text.id() => Format::Text,
                            _ => return None,
                        };
                        cliprdr::encode(wire, bytes).ok()
                    })
                } else { None };
                let _ = connection.queue(Command::Reply(data));
            }
            Event::Data(data) => {
                if let Some((generation, epoch, kind, _, manual)) = self.pending.take()
                    && (self.active || manual) && !self.disabled && epoch == self.epoch
                    && self.offer.is_some_and(|(current, _, _)| current == generation)
                {
                    self.offer = None;
                    if let Ok(bytes) = data.and_then(|data| cliprdr::decode(kind, &data)) {
                        packet(output, if kind == Format::Text { TEXT } else { PNG }, &[&bytes])?;
                    }
                }
                self.request(connection);
            }
            Event::Accepted(_) => {}
        }
        Ok(())
    }

    fn request(&mut self, connection: &Connection) {
        if !self.disabled && (self.manual_receive || self.active && self.policy.auto_receive()) && self.pending.is_none()
            && let Some((generation, id, format)) = self.offer
            && connection.queue(Command::Request(id)).is_ok()
        {
            self.pending = Some((generation, self.epoch, format, Instant::now(), self.manual_receive));
            self.manual_receive = false;
        }
    }

    fn focus(&mut self, active: bool, connection: &Connection) {
        if self.active == active { return; }
        self.epoch = self.epoch.wrapping_add(1);
        self.active = active;
        self.local = None;
        self.manual_offer = false;
        self.manual_send_until = None;
        self.manual_receive = false;
        if !active { connection.invalidate_input(); }
        self.advertise(connection);
    }

    fn suspend(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.manual_send_until = None;
        self.manual_offer = false;
        self.manual_receive = false;
        self.local = None;
        self.offer = None;
    }
}

fn send_output(
    connection: &Connection,
    output: &mut impl Write,
    clipboard: &mut Clipboard,
    last_status: &mut String,
    clipboard_enabled: bool,
) -> io::Result<()> {
    let (frame, status, bridge) = {
        let mut state = connection.state.lock().unwrap();
        let certificate = state.certificate.as_ref().map(|c| json!({
            "host": c.host, "port": c.port, "fingerprint": c.fingerprint(), "token": c.token(),
            "subject": c.subject, "issuer": c.issuer, "validFrom": c.valid_from, "validUntil": c.valid_until,
            "validNow": c.valid_now, "changed": c.changed, "previous": c.previous,
        }));
        let status = json!({
            "phase": state.phase,
            "message": state.authentication_error.as_ref().or(state.status.as_ref()).or(state.protocol_error.as_ref()),
            "certificate": certificate,
            "handovers": state.handovers,
            "transportGeneration": state.generation,
            "remoteGraphicsAvailable": state.remote_graphics_generation == Some(state.generation),
        });
        (state.frame.take(), status, state.bridge.clone())
    };
    let status_key = status.to_string();
    if status_key != *last_status {
        json_packet(output, status)?;
        *last_status = status_key;
    }
    if let Some(frame) = frame
        && frame.width <= 4096 && frame.height <= 4096
        && frame.pixels.len() == usize::from(frame.width) * usize::from(frame.height) * 4
    {
        packet(output, FRAME, &[&frame.width.to_be_bytes(), &frame.height.to_be_bytes(), &frame.pixels])?;
    }
    if clipboard_enabled {
        if !clipboard.disabled && (bridge.overflow.load(Ordering::Acquire)
            || clipboard.pending.is_some_and(|(_, _, _, at, _)| at.elapsed() > Duration::from_secs(5)))
        {
            clipboard.disabled = true;
            json_packet(output, json!({ "clipboardStatus": "Clipboard timed out or overflowed. Reconnect to try again." }))?;
        }
        for event in bridge.drain() {
            clipboard.event(event, connection, output)?;
        }
    }
    Ok(())
}

pub(crate) fn run() -> io::Result<()> {
    let mut input = BufReader::new(io::stdin());
    let (kind, data) = read_packet(&mut input, 65_536)?;
    if kind != JSON { return Err(io::ErrorKind::InvalidData.into()); }
    let config: Configuration = serde_json::from_slice(&data).map_err(io::Error::other)?;
    drop(data);
    let mut stdout = BufWriter::new(io::stdout().lock());
    if config.host.is_empty() || config.host.len() > 253 || config.port == 0
        || config.password.len() > 4096 || config.username.len() > 4096
        || !(200..=4096).contains(&config.width) || !(200..=4096).contains(&config.height)
    {
        json_packet(&mut stdout, json!({"phase": "error", "message": "Invalid Remote Desktop configuration"}))?;
        return Ok(());
    }
    let (sender, reader) = mpsc::sync_channel(8);
    std::thread::spawn(move || {
        while let Ok(message) = read_packet(&mut input, MAX_INPUT) {
            if sender.send(message).is_err() { break; }
        }
    });
    let policy = config.clipboard_policy.unwrap_or(if config.clipboard {
        ClipboardPolicy::Bidirectional
    } else { ClipboardPolicy::Off });
    let clipboard_enabled = config.clipboard && policy != ClipboardPolicy::Off;
    let connection = Connection::start(Profile {
        host: config.host, port: config.port, user: config.username,
        domain: (!config.domain.is_empty()).then_some(config.domain), ca: config.trust,
        reconnect: config.reconnect, clipboard: clipboard_enabled, graphics: true,
        desktop_size: (config.width, config.height), handover: None,
    }, config.password);
    let mut clipboard = Clipboard { policy, ..Clipboard::default() };
    let mut last_status = String::new();
    let mut next_frame = Instant::now();
    loop {
        if Instant::now() >= next_frame || connection.finished.load(Ordering::Acquire) {
            send_output(&connection, &mut stdout, &mut clipboard, &mut last_status, clipboard_enabled)?;
            next_frame = Instant::now() + TICK;
            if connection.finished.load(Ordering::Acquire) { break; }
            if connection.flush() { connection.close(); }
        }
        let (kind, body) = match reader.recv_timeout(next_frame.saturating_duration_since(Instant::now())) {
            Ok(message) => message,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
        };
        if kind != JSON {
            let manual = clipboard.manual_send_until.take().is_some_and(|until| Instant::now() <= until);
            if clipboard_enabled && !clipboard.disabled && (manual || clipboard.active && policy.auto_send()) {
                let format = match kind { TEXT => Format::Text, PNG => Format::Png, _ => continue };
                clipboard.manual_offer = manual;
                clipboard.local = Some((format, body));
                clipboard.advertise(&connection);
            }
            continue;
        }
        let Ok(message) = serde_json::from_slice::<Input>(&body) else { continue; };
        match message {
            Input::Close => break,
            Input::Focus { active } => clipboard.focus(active, &connection),
            Input::Key { scan, extended, down } if clipboard.active => {
                let _ = connection.send(vec![keyboard(scan, extended, down)]);
            }
            Input::Pointer { x, y, action, amount } if clipboard.active => {
                if let Some(event) = pointer(x, y, &action, amount) { let _ = connection.send(vec![event]); }
            }
            Input::Resize { width, height, scale } if (200..=4096).contains(&width) && (200..=4096).contains(&height)
                && (100..=500).contains(&scale) => {
                let _ = connection.queue(Command::Resize(width, height, scale));
            }
            Input::ReleaseKeys { keys } => {
                if keys.len() <= 128 {
                    let events = keys.into_iter().map(|key| keyboard(key.scan, key.extended, false)).collect();
                    let _ = connection.queue(Command::Release(events));
                }
            }
            Input::ReleasePointer { x, y, action } if ["left_up", "right_up", "middle_up"].contains(&action.as_str()) => {
                if let Some(event) = pointer(x, y, &action, None) {
                    let _ = connection.queue(Command::Release(vec![event]));
                }
            }
            Input::CancelAssist => connection.invalidate_input(),
            Input::Assist { text, generation, x, y } => {
                let eligible = {
                    let state = connection.state.lock().unwrap();
                    clipboard.active && state.handovers > 0 && state.generation == generation && state.phase == "connected"
                };
                if eligible && !text.is_empty() && text.len() <= 4096 && !text.chars().any(char::is_control) {
                    let events = [pointer(x, y, "left_down", None), pointer(x, y, "left_up", None)]
                        .into_iter().flatten().collect();
                    let epoch = connection.input_epoch.load(Ordering::Acquire);
                    if connection.send(events).is_ok() {
                        let _ = connection.queue(Command::Assisted(SensitiveText(text),
                            connection.input_epoch.clone(), epoch, generation, true));
                    }
                }
            }
            Input::AssistClick { generation, x, y } => {
                let eligible = {
                    let state = connection.state.lock().unwrap();
                    clipboard.active && state.handovers > 0 && state.generation == generation && state.phase == "connected"
                };
                if eligible {
                    let events = [pointer(x, y, "left_down", None), pointer(x, y, "left_up", None)]
                        .into_iter().flatten().collect();
                    let _ = connection.send(events);
                }
            }
            Input::SecurityKeys if connection.state.lock().unwrap().phase == "connected" => {
                let events = vec![keyboard(0x1d, false, true), keyboard(0x38, false, true),
                    keyboard(0x53, true, true), keyboard(0x53, true, false),
                    keyboard(0x38, false, false), keyboard(0x1d, false, false)];
                let _ = connection.send(events);
            }
            Input::ClearClipboard => {
                clipboard.local = None;
                clipboard.manual_send_until = None;
                clipboard.manual_offer = false;
                clipboard.advertise(&connection);
            }
            Input::ClipboardSend if policy == ClipboardPolicy::Manual => {
                clipboard.manual_send_until = Some(Instant::now() + Duration::from_secs(1));
            }
            Input::ClipboardReceive if policy == ClipboardPolicy::Manual => {
                if clipboard.offer.is_some() {
                    clipboard.manual_receive = true;
                    clipboard.request(&connection);
                }
            }
            Input::ClipboardSuspend => clipboard.suspend(),
            _ => {}
        }
    }
    Ok(())
}
