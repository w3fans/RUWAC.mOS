//! Fedora RUWAC RDP transport with a macOS process boundary.
use crate::cliprdr::{Backend, Bridge};
use crate::rdp_trust::{Review, Trust};
use ironrdp::{
    connector,
    pdu::{
        gcc::KeyboardType,
        input::{
            fast_path::{FastPathInputEvent, KeyboardFlags},
            mouse::PointerFlags,
        },
        rdp::{
            capability_sets::MajorPlatformType,
            client_info::{PerformanceFlags, TimezoneInfo},
        },
    },
    session::{ActiveStageBuilder, ActiveStageOutput, image::DecodedImage},
};
use ironrdp_cliprdr::{
    CliprdrClient,
    pdu::{ClipboardFormat, ClipboardFormatId, FormatDataResponse},
};
use ironrdp_tokio::FramedWrite;
use std::{
    cell::RefCell,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use x509_cert::der::Decode;

const INITIAL_DESKTOP_SCALE: u32 = 100;

/// ironrdp-displaycontrol 0.8 expects bare capabilities in its client processor,
/// while the server and MS-RDPEDISP encode an eight-byte DISPLAYCONTROL_HEADER.
/// Validate that header, then delegate capabilities and layout encoding upstream.
struct DisplayControlAdapter(
    ironrdp::displaycontrol::client::DisplayControlClient,
    Option<Arc<Mutex<State>>>,
);
ironrdp_core::impl_as_any!(DisplayControlAdapter);
impl ironrdp::dvc::DvcClientProcessor for DisplayControlAdapter {}
impl ironrdp::dvc::DvcProcessor for DisplayControlAdapter {
    fn channel_name(&self) -> &str {
        ironrdp::displaycontrol::CHANNEL_NAME
    }
    fn start(&mut self, id: u32) -> ironrdp::pdu::PduResult<Vec<ironrdp::dvc::DvcMessage>> {
        if let Some(state) = &self.1 {
            state.lock().unwrap().display_channel_opened = true;
        }
        self.0.start(id)
    }
    fn process(
        &mut self,
        id: u32,
        payload: &[u8],
    ) -> ironrdp::pdu::PduResult<Vec<ironrdp::dvc::DvcMessage>> {
        if let Some(state) = &self.1 {
            state.lock().unwrap().display_capability_messages += 1;
        }
        if payload.len() != 20 || u32::from_le_bytes(payload[4..8].try_into().unwrap()) != 20 {
            return Err(ironrdp::pdu::pdu_other_err!(
                "DisplayControl",
                "Invalid capabilities length"
            ));
        }
        let pdu = ironrdp_core::decode::<ironrdp::displaycontrol::pdu::DisplayControlPdu>(payload)
            .map_err(|e| ironrdp::pdu::decode_err!(e))?;
        if !matches!(
            pdu,
            ironrdp::displaycontrol::pdu::DisplayControlPdu::Caps(_)
        ) {
            return Err(ironrdp::pdu::pdu_other_err!(
                "DisplayControl",
                "Expected capabilities"
            ));
        }
        self.0.process(id, &payload[8..])
    }
}
/// Bound SVC and DVC reassembly before the upstream processor can accumulate bytes.
#[derive(Default)]
struct DisplayFragmentGuard {
    svc: crate::cliprdr::FragmentGuard,
    data: Vec<u8>,
    gfx_channel: Option<u32>,
}
impl DisplayFragmentGuard {
    fn check(&mut self, payload: &[u8]) -> Result<(), String> {
        use ironrdp::dvc::pdu::{DrdynvcDataPdu, DrdynvcServerPdu};
        use ironrdp::pdu::rdp::vc::{ChannelControlFlags, ChannelPduHeader};
        let mut cursor = ironrdp_core::ReadCursor::new(payload);
        let header: ChannelPduHeader =
            ironrdp_core::decode_cursor(&mut cursor).map_err(|_| "Invalid display fragment")?;
        if header.length > 16 * 1024 * 1024 {
            return Err("Display SVC reassembly exceeds cap".into());
        }
        self.svc
            .check(payload)
            .map_err(|_| "Invalid display SVC sequence")?;
        if header.flags.contains(ChannelControlFlags::FLAG_FIRST) {
            self.data.clear();
        }
        self.data.extend_from_slice(cursor.remaining());
        if header.flags.contains(ChannelControlFlags::FLAG_LAST) {
            let message = ironrdp_core::decode::<DrdynvcServerPdu>(&self.data)
                .map_err(|_| "Invalid display DVC message")?;
            let oversize = match message {
                DrdynvcServerPdu::Create(p) => {
                    if p.channel_name() == ironrdp_egfx::CHANNEL_NAME {
                        self.gfx_channel = Some(p.channel_id());
                    }
                    false
                }
                DrdynvcServerPdu::Close(p) => {
                    if self.gfx_channel == Some(p.channel_id()) {
                        self.gfx_channel = None;
                    }
                    false
                }
                DrdynvcServerPdu::Data(ref p) => {
                    let limit = if self.gfx_channel == Some(p.channel_id()) {
                        crate::gfx::MAX_WIRE
                    } else {
                        20
                    };
                    match p {
                        DrdynvcDataPdu::DataFirst(p) => {
                            p.length() as usize > limit || p.data().len() > limit
                        }
                        DrdynvcDataPdu::Data(p) => p.data().len() > limit,
                    }
                }
                _ => false,
            };
            self.data.clear();
            if oversize {
                return Err("Display capability DVC reassembly exceeds cap".into());
            }
        }
        Ok(())
    }
}
struct SensitiveUnits(Vec<u16>);
impl Drop for SensitiveUnits {
    fn drop(&mut self) {
        self.0.fill(0);
    }
}
struct SensitiveText(String);
impl Drop for SensitiveText {
    fn drop(&mut self) {
        unsafe {
            self.0.as_bytes_mut().fill(0);
        }
    }
}
enum Command {
    Assisted(SensitiveText, Arc<AtomicU64>, u64, u64, bool),
    Input(Vec<FastPathInputEvent>, Arc<AtomicU64>, u64, u64),
    Release(Vec<FastPathInputEvent>),
    Resize(u16, u16, u32),
    Copy(Vec<ClipboardFormat>),
    Request(ClipboardFormatId),
    Reply(Option<Vec<u8>>),
}
#[derive(Clone)]
pub(crate) struct Profile {
    host: String,
    port: u16,
    user: String,
    domain: Option<String>,
    ca: Option<String>,
    reconnect: bool,
    desktop_size: (u16, u16),
    graphics: bool,
    clipboard: bool,
    handover: Option<Arc<crate::handover::Plan>>,
}
impl Profile {
    fn next_attempt(&mut self) -> Self {
        let mut connection = self.clone();
        // A server-issued handover credential is consumed by one connection only.
        // Any ordinary retry starts again with the saved service login.
        connection.handover = self.handover.take();
        connection
    }
}
/// Observe only protocol boundaries, never packet contents or credentials.
struct ProgressTls<S> {
    stream: S,
    state: Arc<Mutex<State>>,
}
impl<S: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for ProgressTls<S> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}
impl<S: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for ProgressTls<S> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let result = std::pin::Pin::new(&mut self.stream).poll_write(cx, buf);
        if matches!(result,std::task::Poll::Ready(Ok(n))if n>0) {
            let stage = match buf.first() {
                Some(0x30) => Some("CredSSP exchange"),
                Some(0x03) => Some("RDP session negotiation / licensing / activation"),
                _ => None,
            };
            if let Some(stage) = stage {
                self.state.lock().unwrap().connection_stage = stage.into();
            }
        }
        result
    }
    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.stream).poll_flush(cx)
    }
    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}
struct Frame {
    generation: u64,
    width: u16,
    height: u16,
    pixels: Vec<u8>,
}
#[derive(Default)]
struct State {
    handover: Option<Arc<crate::handover::Plan>>,
    handovers: u32,
    generation: u64,
    connection_stage: String,
    connection_attempt: u64,
    phase: String,
    frame: Option<Frame>,
    remote_graphics_generation: Option<u64>,
    frames: u64,
    connected_since: Option<std::time::Instant>,
    reconnect_attempt: u32,
    reconnect_elapsed: Duration,
    reconnect_background: bool,
    display_cap: Option<u64>,
    display_channel_opened: bool,
    display_capability_messages: u64,
    clipboard_channel_negotiated: bool,
    display_request: Option<(u16, u16)>,
    desktop_size: Option<(u16, u16)>,
    decoded_sizes: std::collections::VecDeque<(u16, u16)>,
    reactivating: bool,
    cadence: std::collections::VecDeque<std::time::Instant>,
    bridge: Bridge,
    status: Option<String>,
    certificate: Option<Review>,
    verified_tls_sha256: Option<String>,
    authentication_error: Option<String>,
    protocol_error: Option<String>,
}
/// The permit covers channel and deferred entries, including payload bytes.
/// Dropping/rejecting a command releases it without replaying rejected input.
#[derive(Default)]
struct QueueBudget {
    count: usize,
    bytes: usize,
}
struct QueuePermit {
    budget: Arc<Mutex<QueueBudget>>,
    bytes: usize,
}
impl Drop for QueuePermit {
    fn drop(&mut self) {
        let mut b = self.budget.lock().unwrap();
        b.count -= 1;
        b.bytes -= self.bytes;
    }
}
struct QueuedCommand {
    command: Command,
    _permit: QueuePermit,
    created: std::time::Instant,
    connection_attempt: u64,
}
impl QueuedCommand {
    fn stale(&self, connection_attempt: u64, generation: u64) -> bool {
        self.connection_attempt != connection_attempt || self.command.stale(generation)
    }
}
impl Command {
    fn bytes(&self) -> usize {
        match self {
            Self::Input(e, ..) | Self::Release(e) => e.len().saturating_mul(32),
            Self::Reply(Some(b)) => b.len(),
            Self::Assisted(t, ..) => t.0.len(),
            Self::Copy(f) => f.len().saturating_mul(1024),
            _ => 64,
        }
    }
    fn stale(&self, generation: u64) -> bool {
        matches!(self, Self::Input(_, epoch, expected, transport) if epoch.load(Ordering::Acquire)!=*expected || *transport!=generation)
    }
}
impl QueueBudget {
    fn reserve(
        budget: &Arc<Mutex<Self>>,
        command: Command,
        connection_attempt: u64,
    ) -> Result<QueuedCommand, String> {
        let bytes = command.bytes().saturating_add(128);
        let input = matches!(command, Command::Input(..));
        let mut b = budget.lock().unwrap();
        let (count_cap, byte_cap) = if input {
            (4064, 16 * 1024 * 1024)
        } else {
            (4096, 80 * 1024 * 1024)
        };
        if b.count >= count_cap || bytes > byte_cap - b.bytes.min(byte_cap) {
            return Err("RDP queue is full; input was not queued".into());
        }
        b.count += 1;
        b.bytes += bytes;
        drop(b);
        Ok(QueuedCommand {
            command,
            _permit: QueuePermit {
                budget: budget.clone(),
                bytes,
            },
            created: std::time::Instant::now(),
            connection_attempt,
        })
    }
}
// Completion is signalled even if the worker unwinds. A replacement connection
// waits asynchronously until the preceding authentication transport has closed.
struct WorkerFinished(Arc<AtomicBool>);
impl Drop for WorkerFinished {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}
pub(crate) struct Connection {
    tx: tokio::sync::mpsc::Sender<QueuedCommand>,
    stop: Arc<AtomicBool>,
    recovery: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    state: Arc<Mutex<State>>,
    /// Commands waiting while the session queue is briefly full (slow link),
    /// kept in order; and since when the backlog has not drained.
    backlog: RefCell<std::collections::VecDeque<QueuedCommand>>,
    budget: Arc<Mutex<QueueBudget>>,
    input_epoch: Arc<AtomicU64>,
}
impl Connection {
    fn start(p: Profile, password: String) -> Self {
        let (tx, rx) = tokio::sync::mpsc::channel(128);
        let stop = Arc::new(AtomicBool::new(false));
        let recovery = Arc::new(AtomicBool::new(true));
        let finished = Arc::new(AtomicBool::new(false));
        let done = finished.clone();
        let state = Arc::new(Mutex::new(State {
            phase: "connecting".into(),
            ..State::default()
        }));
        let (halt, st, retry) = (stop.clone(), state.clone(), recovery.clone());
        std::thread::spawn(move || {
            let _done = WorkerFinished(done);
            let result = (|| -> Result<(), String> {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|_| "RDP runtime unavailable".to_string())?;
                rt.block_on(run(p, password, rx, halt, st.clone(), retry))
            })();
            let mut state = st.lock().unwrap();
            state.phase = if result.is_err() {
                "error"
            } else {
                "disconnected"
            }
            .into();
            let failure = result.err();
            // GTK consumes the transient status label. Retain the sanitized
            // terminal failure for authenticated diagnostics after that update.
            if state.authentication_error.is_none()
                && state.certificate.is_none()
                && state.protocol_error.is_none()
            {
                state.protocol_error = failure.clone();
            }
            state.status = Some(
                failure
                    .or_else(|| state.protocol_error.clone())
                    .unwrap_or_else(|| "RDP disconnected".into()),
            );
        });
        Self {
            tx,
            stop,
            recovery,
            finished,
            state,
            backlog: RefCell::default(),
            budget: Arc::default(),
            input_epoch: Arc::default(),
        }
    }
    fn send(&self, events: Vec<FastPathInputEvent>) -> Result<(), String> {
        // Only pure pointer positions can be superseded by the next position.
        // Wheel deltas are intentional input: retain their exact order alongside
        // clicks/keys in the bounded, generation-checked queue. Queue exhaustion
        // returns an error rather than silently acknowledging a lost gesture.
        let motion = events.iter().all(
            |e| matches!(e, FastPathInputEvent::MouseEvent(m) if m.flags == PointerFlags::MOVE),
        );
        if motion && (self.tx.capacity() < 32 || !self.backlog.borrow().is_empty()) {
            return Ok(());
        }
        let generation = self.state.lock().unwrap().generation;
        self.queue(Command::Input(
            events,
            self.input_epoch.clone(),
            self.input_epoch.load(Ordering::Acquire),
            generation,
        ))
    }
    /// Queue a command in order. A full session queue (slow network, busy
    /// decoder) defers it instead of failing; only a closed session fails.
    fn queue(&self, c: Command) -> Result<(), String> {
        let connection_attempt = self.state.lock().unwrap().connection_attempt;
        if self.flush() {
            self.close();
            return Err("RDP queued input expired; reconnect".into());
        }
        let c = QueueBudget::reserve(&self.budget, c, connection_attempt)?;
        let mut backlog = self.backlog.borrow_mut();
        if backlog.is_empty() {
            match self.tx.try_send(c) {
                Ok(()) => return Ok(()),
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                    return Err("RDP disconnected; input not sent".into());
                }
                Err(tokio::sync::mpsc::error::TrySendError::Full(c)) => backlog.push_back(c),
            }
        } else {
            backlog.push_back(c);
        }
        Ok(())
    }
    fn invalidate_input(&self) {
        self.input_epoch.fetch_add(1, Ordering::AcqRel);
        self.backlog
            .borrow_mut()
            .retain(|c| !matches!(c.command, Command::Input(..) | Command::Assisted(..)));
    }
    /// Absolute oldest-command age; partial/trickle progress never renews it.
    fn flush(&self) -> bool {
        let (connection_attempt, generation) = {
            let state = self.state.lock().unwrap();
            (state.connection_attempt, state.generation)
        };
        let mut backlog = self.backlog.borrow_mut();
        while let Some(c) = backlog.pop_front() {
            if c.stale(connection_attempt, generation) {
                continue;
            }
            if c.created.elapsed() > Duration::from_secs(30) {
                backlog.push_front(c);
                return true;
            }
            match self.tx.try_send(c) {
                Ok(()) => (),
                Err(tokio::sync::mpsc::error::TrySendError::Full(c)) => {
                    backlog.push_front(c);
                    break;
                }
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => backlog.clear(),
            }
        }
        backlog
            .front()
            .is_some_and(|c| c.created.elapsed() > Duration::from_secs(30))
    }
    fn close(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}
impl Drop for Connection {
    fn drop(&mut self) {
        self.close();
    }
}
fn keepalive(tcp: &tokio::net::TcpStream) {
    use std::os::fd::AsRawFd;
    let fd = tcp.as_raw_fd();
    let set = |level, name, value: libc::c_int| unsafe {
        libc::setsockopt(
            fd,
            level,
            name,
            (&value as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    set(libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1);
    #[cfg(target_os = "macos")]
    set(libc::IPPROTO_TCP, libc::TCP_KEEPALIVE, 30);
    #[cfg(not(target_os = "macos"))]
    set(libc::IPPROTO_TCP, libc::TCP_KEEPIDLE, 30);
    set(libc::IPPROTO_TCP, libc::TCP_KEEPINTVL, 10);
    set(libc::IPPROTO_TCP, libc::TCP_KEEPCNT, 6);
}
async fn run(
    mut p: Profile,
    password: String,
    mut input: tokio::sync::mpsc::Receiver<QueuedCommand>,
    halt: Arc<AtomicBool>,
    state: Arc<Mutex<State>>,
    recovery: Arc<AtomicBool>,
) -> Result<(), String> {
    // Setup and backoff share one foreground budget. Afterwards keep trying
    // quietly, so an endpoint returning online needs no new profile/tab.
    let mut failures = 0u32;
    let mut recovery_began = std::time::Instant::now();
    let mut setup_limit = crate::rdp_retry::SETUP_LIMIT;
    let mut handovers = 0u32;
    let mut first = true;
    loop {
        {
            let mut st = state.lock().unwrap();
            if let Some(size) = st.desktop_size {
                p.desktop_size = size;
            }
            st.generation += 1;
            st.connection_attempt += 1;
            st.phase = if first { "connecting" } else { "reconnecting" }.into();
            st.frame = None;
            st.frames = 0;
            st.connected_since = None;
        }
        if halt.load(Ordering::Relaxed) {
            return Ok(());
        }
        if !first {
            {
                let mut st = state.lock().unwrap();
                st.frame = None;
                st.display_cap = None;
                st.display_channel_opened = false;
                st.display_capability_messages = 0;
                st.reactivating = true;
                st.bridge.reset();
                // A retried setup failure must not linger as this
                // connection's final error once it succeeds.
                st.protocol_error = None;
            }
            while input.try_recv().is_ok() {}
            let delay = if failures > 0 {
                let elapsed = recovery_began.elapsed();
                let plan = crate::rdp_retry::plan(elapsed, failures);
                setup_limit = plan.setup;
                let mut st = state.lock().unwrap();
                st.reconnect_attempt = failures;
                st.reconnect_elapsed = elapsed;
                st.reconnect_background = plan.background;
                st.status = Some(if plan.background {
                    "Connection unavailable · retrying saved connection in 15 seconds · Reconnect to try now".into()
                } else {
                    format!("Reconnecting · attempt {failures} · Reconnect to try now")
                });
                plan.delay
            } else {
                setup_limit = crate::rdp_retry::SETUP_LIMIT;
                state.lock().unwrap().status = Some("Reconnecting · GNOME session handover".into());
                Duration::from_millis(100)
            };
            // A redirected GNOME endpoint has a short-lived authentication
            // token. Do not spend the ordinary TCP budget retrying stale tokens.
            if p.handover.is_some() {
                setup_limit = setup_limit.min(Duration::from_secs(10));
            }
            let until = tokio::time::Instant::now() + delay;
            while tokio::time::Instant::now() < until {
                if halt.load(Ordering::Relaxed) {
                    return Ok(());
                }
                if failures > 0 && !recovery.load(Ordering::Acquire) {
                    return Err("Automatic recovery paused; reconnect to retry".into());
                }
                tokio::time::sleep_until(
                    until.min(tokio::time::Instant::now() + Duration::from_millis(50)),
                )
                .await;
            }
        }
        first = false;
        // next_attempt consumes the one-use token; retain only whether this
        // attempt used it, never the token itself, for failure classification.
        let redirected = p.handover.is_some();
        let result = run_session(
            p.next_attempt(),
            password.clone(),
            &mut input,
            halt.clone(),
            state.clone(),
            setup_limit,
        )
        .await;
        let stable = state
            .lock()
            .unwrap()
            .connected_since
            .is_some_and(|at| at.elapsed() >= Duration::from_secs(30));
        if stable {
            failures = 0;
            handovers = 0;
            recovery_began = std::time::Instant::now();
        }
        if let Some(plan) = state.lock().unwrap().handover.take() {
            handovers += 1;
            if handovers > 4 {
                return Err("GNOME handover limit reached".into());
            }
            p.handover = Some(plan);
            failures = 0;
            continue;
        }
        // Transport-level failures (including a connection that closes or
        // stalls during setup) are retried; authentication, certificate and
        // server-initiated disconnects are not.
        let retry = state.lock().unwrap().authentication_error.is_none()
            && result.as_ref().err().is_some_and(|e| {
                matches!(
                    e.as_str(),
                    "RDP TCP connection failed"
                        | "RDP stream disconnected"
                        | "RDP response write timeout"
                        | "RDP response write failed"
                        | "RDP reactivation read failed"
                        | "RDP reactivation write failed"
                        | "RDP reactivation timed out"
                        | "RDP security negotiation failed"
                        | "RDP protocol/session setup failed"
                ) || e.starts_with("RDP connection timed out")
            });
        // A later drop from an already rendered desktop is ordinary network
        // recovery, even though that connection originally used a redirect.
        // Re-entering the service after a failed redirect setup creates another
        // greeter while the original authentication may still be pending.
        // Release this transport instead; only an explicit reconnect starts
        // a new sign-in. Existing remote desktop processes are not stopped.
        if retry && redirected && state.lock().unwrap().connected_since.is_none() {
            return Err(
                "GNOME session handover failed; automatic recovery paused. Reconnect to retry"
                    .into(),
            );
        }
        if !p.reconnect || !retry || !recovery.load(Ordering::Acquire) {
            return result;
        }
        failures = failures.saturating_add(1);
    }
}
fn encode_resize(
    active: &mut ironrdp::session::ActiveStage,
    w: u16,
    h: u16,
    scale: u32,
) -> Option<ironrdp::session::SessionResult<Vec<u8>>> {
    let dvc = active.get_dvc::<DisplayControlAdapter>()?;
    let id = dvc.channel_id()?;
    let client = &dvc
        .channel_processor_downcast_ref::<DisplayControlAdapter>()?
        .0;
    let messages =
        match client.encode_single_primary_monitor(id, w.into(), h.into(), Some(scale), None) {
            Ok(m) => m,
            Err(_) => return None,
        };
    Some(
        active.process_svc_processor_messages(ironrdp::svc::SvcProcessorMessages::<
            ironrdp::dvc::DrdynvcClient,
        >::new(messages)),
    )
}
fn connector_config(username: String, password: String) -> connector::Config {
    connector::Config {
        support_dyn_vc_gfx_protocol: false,
        enable_rdstls: false,
        redirected_session_id: None,
        credentials: connector::Credentials::UsernamePassword { username, password },
        domain: None,
        enable_tls: false,
        enable_credssp: true,
        keyboard_type: KeyboardType::IbmEnhanced,
        keyboard_subtype: 0,
        keyboard_layout: 0x0409,
        keyboard_functional_keys_count: 12,
        ime_file_name: String::new(),
        dig_product_id: String::new(),
        desktop_size: connector::DesktopSize {
            width: 1280,
            height: 720,
        },
        bitmap: None,
        client_build: 0,
        client_name: "RUWAC".into(),
        client_dir: String::new(),
        platform: MajorPlatformType::UNIX,
        enable_server_pointer: true,
        request_data: Some(ironrdp::pdu::nego::NegoRequestData::cookie("RUWAC".into())),
        autologon: false,
        enable_audio_playback: false,
        compression_type: None,
        pointer_software_rendering: true,
        multitransport_flags: None,
        performance_flags: PerformanceFlags::default(),
        // MS-RDPBCGR requires 100..500; zero also makes deviceScaleFactor
        // invalid and causes the server to ignore the pair.
        desktop_scale_factor: INITIAL_DESKTOP_SCALE,
        hardware_id: None,
        license_cache: None,
        timezone_info: TimezoneInfo::default(),
        alternate_shell: String::new(),
        work_dir: String::new(),
    }
}
fn tls_builder(trust: &Trust) -> Result<native_tls::TlsConnectorBuilder, String> {
    let mut tls = native_tls::TlsConnector::builder();
    match trust {
        Trust::System => {}
        Trust::CaFile(path) => {
            let pem = read_certificate_authority(path)?;
            tls.add_root_certificate(
                native_tls::Certificate::from_pem(&pem).map_err(|_| "CA certificate invalid")?,
            );
        }
        Trust::Leaf(_) => {
            // This is provisional encrypted TLS, not authorization. An exact
            // endpoint-bound leaf match and validity check precede CredSSP.
            tls.danger_accept_invalid_certs(true)
                .danger_accept_invalid_hostnames(true);
        }
    }
    Ok(tls)
}
async fn inspect_certificate(p: &Profile, previous: &Trust) -> Result<Review, String> {
    let tcp = tokio::net::TcpStream::connect((p.host.as_str(), p.port))
        .await
        .map_err(|_| "Certificate inspection TCP connection failed")?;
    tcp.set_nodelay(true)
        .map_err(|_| "Certificate inspection socket configuration failed")?;
    let addr = tcp
        .local_addr()
        .map_err(|_| "Certificate inspection address unavailable")?;
    // Only X.224 security negotiation and TLS run. Empty credentials, no
    // connect_finalize, no static channels, no authentication or framebuffer.
    let mut connector =
        connector::ClientConnector::new(connector_config(String::new(), String::new()), addr);
    let mut framed = ironrdp_tokio::TokioFramed::new(tcp);
    ironrdp_tokio::connect_begin(&mut framed, &mut connector)
        .await
        .map_err(|_| "Certificate inspection security negotiation failed")?;
    let (stream, remaining) = framed.into_inner();
    if !remaining.is_empty() {
        return Err("Unexpected certificate inspection pre-TLS payload".into());
    }
    let mut builder = native_tls::TlsConnector::builder();
    builder
        .danger_accept_invalid_certs(true)
        .danger_accept_invalid_hostnames(true);
    let tls = tokio_native_tls::TlsConnector::from(
        builder
            .build()
            .map_err(|_| "Certificate inspection TLS unavailable")?,
    );
    let stream = tls
        .connect(&p.host, stream)
        .await
        .map_err(|_| "Certificate inspection TLS failed")?;
    let der = stream
        .get_ref()
        .peer_certificate()
        .map_err(|_| "Certificate inspection peer unavailable")?
        .ok_or("Certificate inspection peer missing")?
        .to_der()
        .map_err(|_| "Certificate inspection DER invalid")?;
    Review::from_der(&der, &p.host, p.port, previous)
}
async fn run_session(
    p: Profile,
    password: String,
    input: &mut tokio::sync::mpsc::Receiver<QueuedCommand>,
    halt: Arc<AtomicBool>,
    state: Arc<Mutex<State>>,
    setup_limit: Duration,
) -> Result<(), String> {
    let gfx: crate::gfx::Shared = Arc::new(Mutex::new(crate::gfx::Pending::default()));
    let session = async {
        let tcp = tokio::net::TcpStream::connect((p.host.as_str(), p.port))
            .await
            .map_err(|_| "RDP TCP connection failed".to_string())?;
        // Interactive RDP and CredSSP records must not wait for TCP packet coalescing.
        tcp.set_nodelay(true)
            .map_err(|_| "RDP socket configuration failed".to_string())?;
        keepalive(&tcp);
        let addr = tcp
            .local_addr()
            .map_err(|_| "RDP socket address unavailable".to_string())?;
        let mut config = connector_config(
            p.user.clone(),
            if p.handover.is_some() {
                String::new()
            } else {
                password
            },
        );
        config.domain = p.domain.clone();
        config.desktop_size = connector::DesktopSize {
            width: p.desktop_size.0,
            height: p.desktop_size.1,
        };
        if let Some(plan) = p.handover.as_ref() {
            config.enable_rdstls = true;
            config.enable_credssp = false;
            config.redirected_session_id = Some(plan.session);
            config.request_data = Some(ironrdp::pdu::nego::NegoRequestData::routing_token(
                plan.routing_token()?,
            ));
            config.credentials = connector::Credentials::UsernamePassword {
                username: plan.username()?,
                password: String::new(),
            };
        }
        if p.graphics {
            config.support_dyn_vc_gfx_protocol = true;
            config.bitmap = Some(connector::BitmapConfig {
                color_depth: 32,
                lossy_compression: false,
                codecs: Default::default(),
            });
        }
        let bridge = state.lock().unwrap().bridge.clone();
        let cap_state = state.clone();
        let mut dynamic =
            ironrdp::dvc::DrdynvcClient::new().with_dynamic_channel(DisplayControlAdapter(
                ironrdp::displaycontrol::client::DisplayControlClient::new(move |caps| {
                    cap_state.lock().unwrap().display_cap = Some(caps.max_monitor_area());
                    Ok(Vec::new())
                }),
                Some(state.clone()),
            ));
        if p.graphics {
            dynamic = dynamic.with_dynamic_channel(crate::gfx::Channel::new(gfx.clone()));
        }
        let mut connector =
            connector::ClientConnector::new(config, addr).with_static_channel(dynamic);
        // Global desktop isolation excludes CLIPRDR itself, not just its data.
        // Live per-view policies still operate over enabled connections.
        if p.clipboard {
            connector =
                connector.with_static_channel(CliprdrClient::new(Box::new(Backend::new(bridge))));
        }
        let mut framed = ironrdp_tokio::TokioFramed::new(tcp);
        state.lock().unwrap().status = Some("RDP security negotiation…".into());
        let upgrade = ironrdp_tokio::connect_begin(&mut framed, &mut connector)
            .await
            .map_err(|_| "RDP security negotiation failed".to_string())?;
        let (stream, leftover) = framed.into_inner();
        if !leftover.is_empty() {
            return Err("Unexpected pre-TLS payload".into());
        }
        let trust = Trust::parse(p.ca.as_deref(), &p.host, p.port)?;
        let tls = tokio_native_tls::TlsConnector::from(
            tls_builder(&trust)?
                .build()
                .map_err(|_| "TLS initialization failed".to_string())?,
        );
        let mut tls = match tls.connect(&p.host, stream).await {
            Ok(tls) => tls,
            Err(_) => {
                if !trust.is_pinned() {
                    if let Ok(review) = inspect_certificate(&p, &trust).await {
                        state.lock().unwrap().certificate = Some(review);
                        return Err("RDP certificate needs approval; review its fingerprint before connecting".into());
                    }
                }
                return Err("TLS certificate/hostname validation failed".into());
            }
        };
        let der = tls
            .get_ref()
            .peer_certificate()
            .map_err(|_| "Peer certificate unavailable".to_string())?
            .ok_or("Peer certificate missing")?
            .to_der()
            .map_err(|_| "Peer certificate invalid".to_string())?;
        if let Err(error) = trust.verify_leaf(&der, &p.host, p.port) {
            if let Ok(review) = Review::from_der(&der, &p.host, p.port, &trust) {
                state.lock().unwrap().certificate = Some(review);
            }
            return Err(error);
        }

        if p.handover.is_some() {
            let fingerprint = Review::from_der(&der, &p.host, p.port, &trust)?.fingerprint();
            if state.lock().unwrap().verified_tls_sha256.as_deref() != Some(fingerprint.as_str()) {
                return Err("GNOME handover changed the authenticated endpoint certificate".into());
            }
        }
        if let Some(plan) = p.handover.as_ref() {
            state.lock().unwrap().connection_stage = "GNOME RDSTLS handover".into();
            crate::handover::authenticate(&mut tls, plan).await?;
        }
        let cert = x509_cert::Certificate::from_der(&der)
            .map_err(|_| "Peer certificate decoding failed".to_string())?;
        state.lock().unwrap().verified_tls_sha256 =
            Some(Review::from_der(&der, &p.host, p.port, &trust)?.fingerprint());
        let key = cert
            .tbs_certificate
            .subject_public_key_info
            .subject_public_key
            .as_bytes()
            .ok_or("Peer key unavailable")?
            .to_vec();
        let upgraded = ironrdp_tokio::mark_as_upgraded(upgrade, &mut connector);
        let mut framed = ironrdp_tokio::TokioFramed::new(ProgressTls {
            stream: tls,
            state: state.clone(),
        });
        let mut network = ironrdp_tokio::reqwest::ReqwestNetworkClient::new();
        state.lock().unwrap().status = Some("RDP CredSSP / session activation…".into());
        let result = ironrdp_tokio::connect_finalize(
            upgraded,
            connector,
            &mut framed,
            &mut network,
            p.host.clone().into(),
            key,
            None,
        )
        .await
        .map_err(|error| {
            let code = match error.kind() {
                connector::ConnectorErrorKind::Credssp(sspi) => {
                    format!("credssp:{:?}", sspi.error_type)
                }
                connector::ConnectorErrorKind::AccessDenied => "access_denied".into(),
                connector::ConnectorErrorKind::Negotiation(_) => "negotiation".into(),
                connector::ConnectorErrorKind::Encode(_) => "encode".into(),
                connector::ConnectorErrorKind::Decode(_) => "decode".into(),
                _ => "session_protocol".into(),
            };
            if matches!(
                error.kind(),
                connector::ConnectorErrorKind::Credssp(_)
                    | connector::ConnectorErrorKind::AccessDenied
            ) {
                state.lock().unwrap().authentication_error = Some(code);
                if p.graphics { "RDP service authentication failed; verify the service username/password, separate from GNOME User Login".to_string() } else { "RDP authentication/session setup failed".to_string() }
            } else {
                state.lock().unwrap().protocol_error = Some(code);
                "RDP protocol/session setup failed".to_string()
            }
        })?;
        if result.desktop_size.width == 0
            || result.desktop_size.height == 0
            || result.desktop_size.width > 4096
            || result.desktop_size.height > 4096
        {
            return Err("Remote desktop exceeds framebuffer limits".into());
        }
        Ok::<_, String>((result, framed))
    };
    let (result, framed) = tokio::select! {r=tokio::time::timeout(setup_limit,session)=>r.map_err(|_|format!("RDP connection timed out during {}",state.lock().unwrap().connection_stage))??,_=async{while !halt.load(Ordering::Relaxed){tokio::time::sleep(Duration::from_millis(50)).await;}}=>return Ok(())};
    let activation_factory = result.activation_factory.clone();
    let mut image = DecodedImage::new(
        ironrdp::graphics::image_processing::PixelFormat::BgrX32,
        result.desktop_size.width,
        result.desktop_size.height,
    );
    let io_channel = result.io_channel_id;
    let clip_channel = result
        .static_channels
        .get_channel_id_by_type::<CliprdrClient>();
    state.lock().unwrap().clipboard_channel_negotiated = clip_channel.is_some();
    let dvc_channel = result
        .static_channels
        .get_channel_id_by_type::<ironrdp::dvc::DrdynvcClient>();
    let mut display_fragments = DisplayFragmentGuard::default();
    let mut fragments = crate::cliprdr::FragmentGuard::default();
    let mut active = ActiveStageBuilder {
        static_channels: result.static_channels,
        user_channel_id: result.user_channel_id,
        io_channel_id: result.io_channel_id,
        message_channel_id: result.message_channel_id,
        share_id: result.share_id,
        compression_type: result.compression_type,
        enable_server_pointer: result.enable_server_pointer,
        pointer_software_rendering: result.pointer_software_rendering,
    }
    .build();
    state.lock().unwrap().status = Some("Connected".into());
    let (mut reader, mut writer) = ironrdp_tokio::split_tokio_framed(framed);
    let mut requested_desktop_scale = INITIAL_DESKTOP_SCALE;
    // Reactivating the display advances its generation on this same transport.
    let connection_attempt = state.lock().unwrap().connection_attempt;
    // Input queued during authentication belongs to the previous transport (or
    // an unready channel). Discard it before processing this connection's PDUs.
    // Fresh clipboard initialization is driven by the new channel callbacks.
    while input.try_recv().is_ok() {}
    loop {
        if state
            .lock()
            .unwrap()
            .bridge
            .overflow
            .load(Ordering::Relaxed)
        {
            return Err("CLIPRDR queue exceeded safety bounds".into());
        }
        if halt.load(Ordering::Relaxed) {
            // Give queued modifier/button releases a bounded flush before closing the socket.
            let _ = tokio::time::timeout(Duration::from_millis(250), async {
                for _ in 0..128 {
                    match input.try_recv() {
                        Ok(QueuedCommand {
                            command: Command::Release(events),
                            connection_attempt: queued_attempt,
                            ..
                        }) if queued_attempt == connection_attempt => {
                            if let Ok(outputs) = active.process_fastpath_input(&mut image, &events)
                            {
                                for output in outputs {
                                    if let ActiveStageOutput::ResponseFrame(bytes) = output {
                                        if writer.write_all(&bytes).await.is_err() {
                                            return;
                                        }
                                    }
                                }
                            }
                        }
                        Ok(_) => (),
                        Err(_) => break,
                    }
                }
            })
            .await;
            return Ok(());
        }
        let mut received_pdu = false;
        let mut outputs = tokio::select! {
         pdu=reader.read_pdu()=>{
            let(action,bytes)=pdu.map_err(|_|"RDP stream disconnected".to_string())?;
            received_pdu = true;
            if action==ironrdp::pdu::Action::X224{if let Ok(ctx)=ironrdp::pdu::mcs::decode_send_data_indication(&bytes){if p.graphics && ctx.channel_id==io_channel {
                if let Some(plan)=crate::handover::parse(ctx.user_data)? {
                    {let mut st=state.lock().unwrap();st.handovers+=1;st.handover=Some(Arc::new(plan));}return Ok(());
                }
            }if Some(ctx.channel_id)==clip_channel{fragments.check(ctx.user_data)?;}if Some(ctx.channel_id)==dvc_channel{display_fragments.check(ctx.user_data)?;}}}active.process(&mut image,action,&bytes).map_err(|e|crate::gfx::decoder_location(&e))?},
         command=input.recv()=>{let Some(queued)=command else{return Ok(());};
            if queued.stale(connection_attempt, state.lock().unwrap().generation) { continue; }
            if queued.created.elapsed()>Duration::from_secs(30) { return Err("RDP queued command expired".into()); }
            let QueuedCommand { command, _permit, .. }=queued;
            match command {
            Command::Resize(w, h, scale) => {
                let size_changed = (image.width(), image.height()) != (w, h);
                if !size_changed && scale == requested_desktop_scale {
                    state.lock().unwrap().status = Some(format!("Connected · remote {w}×{h}"));
                    vec![]
                } else {
                    let ready = active.get_dvc::<DisplayControlAdapter>()
                        .and_then(|d| d.channel_processor_downcast_ref::<DisplayControlAdapter>())
                        .is_some_and(|d| d.0.ready());
                    let within_cap = state.lock().unwrap().display_cap
                        .is_some_and(|max| u64::from(w) * u64::from(h) <= max);
                    if !ready || !within_cap {
                        state.lock().unwrap().status = Some("Display Control unsupported or not ready · local fit fallback".into());
                        vec![]
                    } else if let Some(Ok(bytes)) = encode_resize(&mut active, w, h, scale) {
                        requested_desktop_scale = scale;
                        let mut st = state.lock().unwrap();
                        if size_changed {
                            st.display_request = Some((w, h));
                            st.status = Some(format!("Display Control request {w}×{h}; awaiting framebuffer"));
                        } else {
                            st.status = Some(format!("Display Control scale requested · {scale}%"));
                        }
                        vec![ActiveStageOutput::ResponseFrame(bytes)]
                    } else {
                        state.lock().unwrap().status = Some("Display Control rejected; local fit remains available".into());
                        vec![]
                    }
                }
            },
            Command::Assisted(text, epoch, expected, generation, submit)=>{
                let mut completed=true;
                let mut units=SensitiveUnits(text.0.encode_utf16().collect());
                for chunk in units.0.chunks(32) {
                    if halt.load(Ordering::Acquire) || epoch.load(Ordering::Acquire)!=expected || state.lock().unwrap().generation!=generation || state.lock().unwrap().reactivating { completed=false;break; }
                    let events:Vec<_>=chunk.iter().flat_map(|u|[FastPathInputEvent::UnicodeKeyboardEvent(KeyboardFlags::empty(),*u),FastPathInputEvent::UnicodeKeyboardEvent(KeyboardFlags::RELEASE,*u)]).collect();
                    let outputs=active.process_fastpath_input(&mut image,&events).map_err(|_|"Assisted input encoding failed".to_string())?;
                    for output in outputs { if let ActiveStageOutput::ResponseFrame(bytes)=output { tokio::time::timeout(Duration::from_secs(10),writer.write_all(&bytes)).await.map_err(|_|"Assisted input write timeout")?.map_err(|_|"Assisted input write failed")?; } }
                }
                units.0.fill(0);
                if submit && completed && !halt.load(Ordering::Acquire) && epoch.load(Ordering::Acquire)==expected && state.lock().unwrap().generation==generation && !state.lock().unwrap().reactivating {
                    let events=[FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(),0x1c),FastPathInputEvent::KeyboardEvent(KeyboardFlags::RELEASE,0x1c)];
                    let outputs=active.process_fastpath_input(&mut image,&events).map_err(|_|"GNOME submit encoding failed".to_string())?;
                    for output in outputs {if let ActiveStageOutput::ResponseFrame(bytes)=output {tokio::time::timeout(Duration::from_secs(10),writer.write_all(&bytes)).await.map_err(|_|"GNOME submit write timeout")?.map_err(|_|"GNOME submit write failed")?;}}
                }
                vec![]
            },
            Command::Input(events,..) | Command::Release(events)=>active.process_fastpath_input(&mut image,&events).map_err(|_|"RDP input encoding failed".to_string())?,
            command=>{let clip=active.get_svc_processor_mut::<CliprdrClient>().ok_or("CLIPRDR not negotiated")?;
            let messages=match command{Command::Copy(f)=>clip.initiate_copy(&f),Command::Request(f)=>clip.initiate_paste(f),Command::Reply(data)=>clip.submit_format_data(match data{Some(b)=>FormatDataResponse::new_data(b),None=>FormatDataResponse::new_error()}),_=>unreachable!()}.map_err(|_|"CLIPRDR command failed".to_string())?;
            let bytes=active.process_svc_processor_messages(messages).map_err(|_|"CLIPRDR encoding failed".to_string())?;vec![ActiveStageOutput::ResponseFrame(bytes)]}
         }},
         _=tokio::time::sleep(Duration::from_millis(50))=>continue,
        };
        let (gfx_reset, gfx_changed) = crate::gfx::apply(&gfx, &mut image)?;
        if gfx_reset {
            let mut st = state.lock().unwrap();
            st.generation += 1;
            st.reactivating = true;
            st.frame = None;
        }
        if gfx_changed {
            outputs.push(ActiveStageOutput::GraphicsUpdate(
                ironrdp::pdu::geometry::InclusiveRectangle {
                    left: 0,
                    top: 0,
                    right: image.width() - 1,
                    bottom: image.height() - 1,
                },
            ));
        }
        for output in outputs {
            match output {
                ActiveStageOutput::ResponseFrame(bytes) => {
                    tokio::time::timeout(Duration::from_secs(15), writer.write_all(&bytes))
                        .await
                        .map_err(|_| "RDP response write timeout".to_string())?
                        .map_err(|_| "RDP response write failed".to_string())?
                }
                ActiveStageOutput::GraphicsUpdate(rect) => {
                    let mut st = state.lock().unwrap();
                    // A remote bitmap strip counts before a full desktop has been
                    // decoded. Local input redraws do not establish remote readiness.
                    if received_pdu || gfx_changed {
                        st.remote_graphics_generation = Some(st.generation);
                    }
                    st.reactivating = false;
                    st.desktop_size = Some((image.width(), image.height()));
                    let dimensions = (image.width(), image.height());
                    if st.decoded_sizes.back() != Some(&dimensions) {
                        st.decoded_sizes.push_back(dimensions);
                        if st.decoded_sizes.len() > 64 {
                            st.decoded_sizes.pop_front();
                        }
                    }
                    st.phase = "connected".into();
                    st.connected_since
                        .get_or_insert_with(std::time::Instant::now);
                    st.reconnect_background = false;
                    if st.display_request == Some((image.width(), image.height())) {
                        st.display_request = None;
                        st.status = Some(format!(
                            "Connected · remote {}×{}",
                            image.width(),
                            image.height()
                        ));
                    }
                    if rect.right + 1 == image.width() && rect.bottom + 1 == image.height() {
                        st.frames += 1;
                        st.cadence.push_back(std::time::Instant::now());
                        if st.cadence.len() > 128 {
                            st.cadence.pop_front();
                        }
                    }
                    st.frame = Some(Frame {
                        generation: st.generation,
                        width: image.width(),
                        height: image.height(),
                        pixels: image.data().to_vec(),
                    })
                }
                ActiveStageOutput::Terminate(reason) => {
                    // The pinned processor derives this description solely
                    // from numeric MCS/ErrorInfo codes, never wire text.
                    state.lock().unwrap().protocol_error =
                        Some(format!("RDP disconnect: {}", reason.description()));
                    return Ok(());
                }
                ActiveStageOutput::DeactivateAll => {
                    {
                        let mut st = state.lock().unwrap();
                        st.frame = None;
                        st.reactivating = true;
                        st.phase = "display_change".into();
                        st.generation += 1;
                        st.bridge.reset();
                        st.status = Some("Server reactivating display…".into());
                    }
                    while input.try_recv().is_ok() {}
                    let mut sequence = activation_factory.create();
                    let mut buf = ironrdp_core::WriteBuf::new();
                    let reactivation = async {
                        use connector::State;
                        while !sequence.connection_activation_state().is_terminal() {
                            let written = ironrdp_tokio::single_sequence_step_read(
                                &mut reader,
                                &mut sequence,
                                &mut buf,
                            )
                            .await
                            .map_err(|_| "RDP reactivation read failed")?;
                            if written.size().unwrap_or(0) > 0 {
                                writer
                                    .write_all(buf.filled())
                                    .await
                                    .map_err(|_| "RDP reactivation write failed")?;
                            }
                        }
                        Ok::<_, String>(())
                    };
                    tokio::select! {r=tokio::time::timeout(Duration::from_secs(20),reactivation)=>r.map_err(|_|"RDP reactivation timed out")??,_=async{while !halt.load(Ordering::Relaxed){tokio::time::sleep(Duration::from_millis(50)).await;}}=>return Ok(())};
                    if let connector::connection_activation::ConnectionActivationState::Finalized{desktop_size,share_id,enable_server_pointer,pointer_software_rendering}=sequence.connection_activation_state(){
                        if desktop_size.width==0||desktop_size.height==0||desktop_size.width>4096||desktop_size.height>4096{return Err("Reactivated framebuffer exceeds limits".into());}
                        active.set_share_id(share_id);active.set_enable_server_pointer(enable_server_pointer);
                        active.set_fastpath_processor(ironrdp::session::fast_path::ProcessorBuilder{io_channel_id:activation_factory.io_channel_id(),user_channel_id:activation_factory.user_channel_id(),share_id,enable_server_pointer,pointer_software_rendering,bulk_decompressor:None}.build());
                        image=DecodedImage::new(ironrdp::graphics::image_processing::PixelFormat::BgrX32,desktop_size.width,desktop_size.height);
                        state.lock().unwrap().status=Some(format!("Connected · reactivated {}×{}",desktop_size.width,desktop_size.height));
                    } else {return Err("RDP reactivation did not finalize".into());}
                }
                _ => (),
            }
        }
    }
}

fn read_certificate_authority(path: &str) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let file = std::fs::File::open(path).map_err(|_| "Could not read the RDP CA file")?;
    if !file.metadata().map_err(|_| "Could not inspect the RDP CA file")?.is_file() {
        return Err("RDP CA must be a regular file".into());
    }
    let mut bytes = Vec::new();
    file.take(1024 * 1024 + 1).read_to_end(&mut bytes).map_err(|_| "Could not read the RDP CA file")?;
    if bytes.is_empty() || bytes.len() > 1024 * 1024 {
        return Err("RDP CA file is empty or too large".into());
    }
    Ok(bytes)
}

#[cfg(test)]
mod queue_tests {
    use super::*;

    fn connection() -> (Connection, tokio::sync::mpsc::Receiver<QueuedCommand>) {
        let (tx, rx) = tokio::sync::mpsc::channel(128);
        let connection = Connection {
            tx,
            stop: Arc::default(),
            recovery: Arc::default(),
            finished: Arc::default(),
            state: Arc::new(Mutex::new(State {
                connection_attempt: 1,
                generation: 1,
                ..State::default()
            })),
            backlog: RefCell::default(),
            budget: Arc::default(),
            input_epoch: Arc::default(),
        };
        (connection, rx)
    }

    #[test]
    fn reconnect_discards_old_transport_commands_and_releases_their_budget() {
        let (connection, mut receiver) = connection();
        for _ in 0..128 {
            connection.queue(Command::Reply(None)).unwrap();
        }
        connection.queue(Command::Reply(Some(vec![0; 65536]))).unwrap();
        connection.queue(Command::Resize(800, 600, 100)).unwrap();
        connection.queue(Command::Release(vec![])).unwrap();
        assert_eq!(connection.backlog.borrow().len(), 3);

        connection.state.lock().unwrap().generation += 1;
        assert!(!connection.flush());
        assert_eq!(connection.backlog.borrow().len(), 3);
        assert!(
            connection
                .backlog
                .borrow()
                .iter()
                .all(|queued| !queued.stale(1, 2))
        );

        // Even an expired old command cannot trigger the timeout on a new
        // transport. Exercise both the deferred queue and the live channel.
        connection.backlog.borrow_mut().front_mut().unwrap().created -= Duration::from_secs(31);
        {
            let mut state = connection.state.lock().unwrap();
            state.connection_attempt += 1;
            state.generation += 1;
        }
        assert!(!connection.flush());
        assert!(connection.backlog.borrow().is_empty());
        for _ in 0..128 {
            assert!(receiver.try_recv().unwrap().stale(2, 3));
        }
        assert!(receiver.try_recv().is_err());
        {
            let budget = connection.budget.lock().unwrap();
            assert_eq!((budget.count, budget.bytes), (0, 0));
        }

        connection.queue(Command::Resize(1024, 768, 100)).unwrap();
        let fresh = receiver.try_recv().unwrap();
        assert!(!fresh.stale(2, 3));
        assert!(matches!(fresh.command, Command::Resize(1024, 768, 100)));
    }

    #[test]
    fn keyboard_generation_and_input_epoch_still_invalidate_ordinary_input() {
        let (connection, mut receiver) = connection();
        connection
            .send(vec![FastPathInputEvent::KeyboardEvent(
                KeyboardFlags::empty(),
                0x1e,
            )])
            .unwrap();
        let key = receiver.try_recv().unwrap();
        assert!(!key.stale(1, 1));
        assert!(key.stale(1, 2));
        connection.invalidate_input();
        assert!(key.stale(1, 1));
    }
}

#[path = "wire.rs"]
pub(crate) mod wire;
