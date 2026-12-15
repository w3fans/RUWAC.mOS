//! Explicit engine discovery and coexistence. Never replace a live listener.
use ruwac_protocol::{read_frame, request, write_frame};
use serde_json::{Value, json};
use std::{
    fs, io,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct EngineVersion {
    core: [u32; 3],
    mac_revision: Option<u32>,
}

impl EngineVersion {
    fn installed() -> Self {
        Self {
            core: Self::parse_core(env!("CARGO_PKG_VERSION")).expect("numeric core version"),
            mac_revision: ruwac_protocol::mac_port_revision(),
        }
    }

    fn parse_core(package: &str) -> Option<[u32; 3]> {
        let mut parts = package.split('.');
        let core = [
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
        ];
        parts.next().is_none().then_some(core)
    }

    fn from_reply(reply: &Value) -> Option<Self> {
        if reply["name"] != "ruwac" || reply["protocol"] != 0 {
            return None;
        }
        let core = Self::parse_core(reply["package"].as_str()?)?;
        let mac_revision = match reply.get("mac_port_revision") {
            None => None,
            Some(value) => Some(u32::try_from(value.as_u64()?).ok().filter(|revision| *revision > 0)?),
        };
        Some(Self { core, mac_revision })
    }

    fn package(self) -> String {
        let [major, minor, patch] = self.core;
        format!("{major}.{minor}.{patch}")
    }

    fn display(self) -> String {
        let package = self.package();
        match self.mac_revision {
            Some(revision) => format!("{package}m{revision}"),
            None => package,
        }
    }
}

pub(super) fn installed_port_version() -> String {
    EngineVersion::installed().display()
}

pub(super) fn display_version(reply: &Value) -> Option<String> {
    EngineVersion::from_reply(reply).map(EngineVersion::display)
}

fn query(socket: &Path, method: &str) -> io::Result<Value> {
    let mut stream = super::startup::connect(socket)?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    let req = request(method, json!({}));
    write_frame(&mut stream, &req)?;
    let reply = read_frame(&mut stream)?;
    if reply["version"] != 0 || reply["id"] != req.id || reply.get("error").is_some() {
        return Err(io::Error::other("engine discovery response rejected"));
    }
    Ok(reply["result"].clone())
}

pub fn status(socket: &Path) -> io::Result<Value> {
    let installed = EngineVersion::installed();
    let version = match query(socket, "version") {
        Ok(v) => v,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Ok(json!({"installed_cli":installed.package(),"installed_port":installed.display(),
                             "socket":socket,"running":false}));
        }
        Err(e) => return Err(e),
    };
    let running = EngineVersion::from_reply(&version)
        .ok_or_else(|| io::Error::other("engine identity or protocol rejected"))?;
    Ok(json!({"installed_cli":installed.package(),"installed_port":installed.display(),
        "socket":socket,"running":true,"running_engine":running.package(),"running_port":running.display(),
        "matches_installed":running==installed,"capabilities":query(socket,"capabilities")?,
        "activation":"Existing terminals stay on this engine. Use engine new for a separate updated engine; no sessions are migrated."}))
}

pub(super) fn private_directory(path: &Path) -> io::Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => (),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e),
    }
    let m = fs::symlink_metadata(path)?;
    if !m.is_dir() || m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o777 != 0o700 {
        return Err(io::Error::other(
            "engine directory must be owned, nonsymlink and 0700",
        ));
    }
    Ok(())
}

/// Caller selects the current endpoint, but cannot silently reuse a custom
/// checkpoint. The sibling socket and durable history have versioned identities.
pub fn start_separate(current: &Path) -> io::Result<Value> {
    if std::env::var_os("RUWAC_STATE_FILE").is_some() {
        return Err(io::Error::other(
            "engine new refuses RUWAC_STATE_FILE: unset it to create independent history",
        ));
    }
    start_separate_in(current, standard_engine_history)
}

fn standard_engine_history() -> io::Result<PathBuf> {
    let state_home = std::env::var_os("XDG_STATE_HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|p| !p.is_empty())
                .map(|p| PathBuf::from(p).join(".local/state"))
        })
        .ok_or_else(|| {
            io::Error::other("HOME or XDG_STATE_HOME required for durable engine history")
        })?;
    if !state_home.is_absolute() {
        return Err(io::Error::other("state home must be absolute"));
    }
    // Follow the existing default daemon's state-home convention; validate each
    // RUWAC-owned child before descending into it.
    fs::create_dir_all(&state_home)?;
    let directory = state_home.join("RUWAC");
    private_directory(&directory)?;
    Ok(directory.join("engines"))
}

#[cfg(target_os = "macos")]
pub fn start_desktop_separate(current: &Path, history: &Path) -> io::Result<Value> {
    let directory = history.parent().ok_or_else(|| io::Error::other("desktop history parent missing"))?;
    private_directory(directory)?;
    start_separate_in(current, || Ok(directory.join("engines")))
}

#[cfg(target_os = "macos")]
pub fn prepare_desktop_workspace(current: &Path, history: &Path) -> io::Result<Value> {
    if current.file_name().and_then(|name| name.to_str()) != Some("control.sock")
        || !history.is_absolute()
    {
        return Err(io::Error::other("invalid separate desktop workspace paths"));
    }
    let separate = start_desktop_separate(current, history)?;
    let socket = separate["engine"]["socket"].as_str()
        .ok_or_else(|| io::Error::other("separate engine socket missing"))?;
    let gui = Path::new(socket).with_extension("gui.sock");
    let owner = match super::startup::connect(&gui) {
        Ok(stream) => Some(ruwac_pty::platform::same_user_peer(&stream)?),
        Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => None,
        Err(error) => return Err(error),
    };
    Ok(json!({"socket":socket,"gui_pid":owner}))
}

fn start_separate_in(
    current: &Path,
    history_directory: impl FnOnce() -> io::Result<PathBuf>,
) -> io::Result<Value> {
    let parent = current
        .parent()
        .filter(|p| p.is_absolute())
        .ok_or_else(|| {
            io::Error::other("engine new requires an absolute socket with a private parent")
        })?;
    private_directory(parent)?;
    let version = installed_port_version();
    let socket = parent.join(format!("engine-{version}.sock"));
    if socket == current {
        return Err(io::Error::other(
            "already addressing the separate engine; use engine status",
        ));
    }
    // Inspect an existing listener before touching checkpoint directories.
    let existing = status(&socket)?;
    if existing["running"] == true && existing["matches_installed"] != true {
        return Err(io::Error::other(
            "separate socket belongs to another engine version; listener preserved",
        ));
    }
    let engines = history_directory()?;
    private_directory(&engines)?;
    let history = sibling_checkpoint(&socket, &engines)?;
    let started = super::startup::ensure_with_state(&socket, Some(&history))?;
    let report = status(&socket)?;
    if report["running"] != true || report["matches_installed"] != true {
        return Err(io::Error::other(
            "separate engine version verification failed; existing listener preserved",
        ));
    }
    Ok(
        json!({"engine":report,"start_requested":started,"previous_socket":current,
        "history":history,"sessions_migrated":false,
        "gui_argv":["env",format!("RUWAC_STATE_FILE={}",history.display()),format!("RUWAC_SOCKET={}",socket.display()),"ruwac","--socket",socket,"gui","--new-instance"],
        "terminal_argv":["env",format!("RUWAC_STATE_FILE={}",history.display()),format!("RUWAC_SOCKET={}",socket.display()),"ruwac","--socket",socket,"-S","new"]}),
    )
}

fn sibling_checkpoint(socket: &Path, engines: &Path) -> io::Result<PathBuf> {
    // Include the socket identity so two explicit private endpoints cannot share
    // a recovery writer. Encode bytes without lossy UTF-8 conversion.
    let identity: String = socket
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if identity.len() > 200 {
        return Err(io::Error::other(
            "engine socket path exceeds supported length",
        ));
    }
    Ok(engines.join(format!("{identity}.json")))
}

// ---------------------------------------------------------------------------
// Engine inventory, new-work routing and safe retirement.
//
// Inspection is read-only. New-work routing can start an engine or retire an
// idle engine through the atomic daemon checks. Reopening a saved session
// uses its exact checkpoint and does not participate in new-work routing.

const LEGACY_ROUTE_FILE: &str = "route.json";

fn route_file() -> &'static str {
    if ruwac_protocol::mac_port_revision().is_some() {
        "route-macos.json"
    } else {
        LEGACY_ROUTE_FILE
    }
}

fn runtime_directory(default: &Path) -> io::Result<&Path> {
    let parent = default
        .parent()
        .filter(|p| p.is_absolute())
        .ok_or_else(|| io::Error::other("engine socket needs an absolute private parent"))?;
    let m = fs::symlink_metadata(parent)?;
    if !m.is_dir() || m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o777 != 0o700 {
        return Err(io::Error::other(
            "engine directory must be owned, nonsymlink and 0700",
        ));
    }
    Ok(parent)
}

fn call(socket: &Path, method: &str, params: Value) -> io::Result<Value> {
    let mut stream = super::startup::connect(socket)?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.set_write_timeout(Some(Duration::from_secs(3)))?;
    call_on_stream(&mut stream, method, params)
}

pub(crate) fn call_on_stream(
    stream: &mut std::os::unix::net::UnixStream,
    method: &str,
    params: Value,
) -> io::Result<Value> {
    let req = request(method, params);
    write_frame(stream, &req)?;
    let reply = read_frame(stream)?;
    if reply["version"] != 0 || reply["id"] != req.id {
        return Err(io::Error::other("engine response rejected"));
    }
    if let Some(error) = reply.get("error") {
        return Err(io::Error::other(format!(
            "{}: {}",
            error["code"].as_str().unwrap_or("ERROR"),
            error["message"].as_str().unwrap_or("request failed")
        )));
    }
    Ok(reply["result"].clone())
}

fn peer_pid(socket: &Path) -> Option<u32> {
    let stream = super::startup::connect(socket).ok()?;
    stream_pid(&stream)
}

pub(crate) fn stream_pid(stream: &std::os::unix::net::UnixStream) -> Option<u32> {
    ruwac_pty::platform::same_user_peer(stream).ok()
}

#[cfg(target_os = "linux")]
fn gui_version(socket: &Path, pid: u32) -> Option<String> {
    let mut stream = super::startup::connect(&socket.with_extension("gui.sock")).ok()?;
    if stream_pid(&stream) != Some(pid) {
        return None;
    }
    stream.set_read_timeout(Some(Duration::from_secs(1))).ok()?;
    stream
        .set_write_timeout(Some(Duration::from_secs(1)))
        .ok()?;
    let req = request("workspace.describe", json!({}));
    write_frame(&mut stream, &req).ok()?;
    let reply = read_frame(&mut stream).ok()?;
    if reply["version"] != 0 || reply["id"] != req.id || reply.get("error").is_some() {
        return None;
    }
    reply["result"]["gui_version"].as_str().map(str::to_owned)
}

#[cfg(target_os = "linux")]
fn executable(pid: u32) -> (Option<String>, bool) {
    match fs::read_link(format!("/proc/{pid}/exe")) {
        Ok(path) => {
            let text = path.to_string_lossy().into_owned();
            let replaced = text.ends_with(" (deleted)");
            (
                Some(text.trim_end_matches(" (deleted)").to_owned()),
                replaced,
            )
        }
        Err(_) => (None, false),
    }
}

#[cfg(target_os = "macos")]
fn executable(pid: u32) -> (Option<String>, bool) {
    let path = ruwac_pty::platform::mac::executable(pid);
    let replaced = path.as_ref().is_some_and(|binary| !binary.exists());
    (path.map(|binary| binary.to_string_lossy().into_owned()), replaced)
}

/// One engine's read-only description. Never creates, attaches or stops.
pub fn describe_engine(socket: &Path) -> Value {
    let version = match call(socket, "version", json!({})) {
        Ok(v) => v,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            return json!({"socket":socket,"running":false});
        }
        Err(e) => return json!({"socket":socket,"running":false,"error":e.to_string()}),
    };
    let Some(version) = EngineVersion::from_reply(&version) else {
        return json!({"socket":socket,"running":false,"error":"not a compatible RUWAC engine"});
    };
    let health = call(socket, "health", json!({})).unwrap_or(Value::Null);
    let capabilities = call(socket, "capabilities", json!({})).unwrap_or(Value::Null);
    let sessions = call(socket, "session.list", json!({}))
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    // Older engines lack live/ended counts in health; derive them read-only.
    let (mut live, mut ended) = (0u64, 0u64);
    for session in &sessions {
        if let Ok(panes) = call(socket, "pane.list", json!({"session":session["id"]})) {
            for pane in panes.as_array().into_iter().flatten() {
                if pane["ended"] == true || pane["restored"] == true {
                    ended += 1;
                } else {
                    live += 1;
                }
            }
        }
    }
    let pid = health["pid"]
        .as_u64()
        .map(|p| p as u32)
        .or_else(|| peer_pid(socket));
    let (binary, replaced) = pid.map(executable).unwrap_or((None, false));
    json!({
        "socket":socket,"running":true,"version":version.package(),"port":version.display(),"pid":pid,
        "binary":binary,"binary_replaced_on_disk":replaced,
        "sessions":sessions.len(),"live_terminals":live,"ended_terminals":ended,
        "attached_clients":health["clients"],
        "safe_stop":capabilities["safe_stop"] == "daemon.stopIfIdle",
        "confirmed_restart":capabilities["confirmed_restart"] == true,
        "checkpoint_error":health["persistence"]["error"],
    })
}

fn engine_sockets(directory: &Path) -> Vec<std::path::PathBuf> {
    use std::os::unix::fs::FileTypeExt;
    let mut sockets = fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            // GUI API sockets (*.gui.sock) live beside engines and must never
            // receive engine requests.
            (name == "control.sock"
                || (name.starts_with("engine-")
                    && name.ends_with(".sock")
                    && !name.ends_with(".gui.sock")))
                && fs::symlink_metadata(p).is_ok_and(|m| {
                    m.file_type().is_socket()
                        && m.uid() == unsafe { libc::geteuid() }
                        && m.mode() & 0o777 == 0o600
                })
        })
        .collect::<Vec<_>>();
    sockets.sort();
    sockets
}

fn read_route(directory: &Path, file: &str) -> Option<PathBuf> {
    let path = directory.join(file);
    let m = fs::symlink_metadata(&path).ok()?;
    if !m.is_file()
        || m.uid() != unsafe { libc::geteuid() }
        || m.mode() & 0o777 != 0o600
        || m.len() > 4096
    {
        return None;
    }
    let value: Value = serde_json::from_slice(&fs::read(&path).ok()?).ok()?;
    let socket = std::path::PathBuf::from(value["socket"].as_str()?);
    (value["version"] == 1 && socket.parent() == Some(directory)).then_some(socket)
}

fn write_route(directory: &Path, socket: &Path, engine: EngineVersion) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let temporary = directory.join(format!(".route-{}.tmp", std::process::id()));
    let _ = fs::remove_file(&temporary);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&temporary)?;
    file.write_all(
        json!({"version":1,"socket":socket,"engine":engine.display()})
            .to_string()
            .as_bytes(),
    )?;
    file.sync_all()?;
    fs::rename(&temporary, directory.join(route_file()))
}

fn running_version(socket: &Path) -> Option<EngineVersion> {
    EngineVersion::from_reply(&call(socket, "version", json!({})).ok()?)
}

fn desktop_endpoint_absent(socket: &Path) -> bool {
    fs::symlink_metadata(socket.with_extension("gui.sock"))
        .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
}

/// Where existing work is looked up: the recorded route if its engine still
/// runs, otherwise the default socket. Read-only.
pub fn current_route(default: &Path) -> std::path::PathBuf {
    let Ok(directory) = runtime_directory(default) else {
        return default.to_path_buf();
    };
    let active_route = |file| {
        read_route(directory, file).filter(|socket| running_version(socket).is_some_and(|version| {
            serves_new_work(socket, version)
        }))
    };
    active_route(route_file())
        .or_else(|| (route_file() != LEGACY_ROUTE_FILE).then(|| active_route(LEGACY_ROUTE_FILE)).flatten())
        .unwrap_or_else(|| default.to_path_buf())
}

/// List live sessions and discover dormant desktop checkpoints without starting an engine.
pub fn desktop_session_catalog(default: &Path, base_checkpoint: &Path) -> io::Result<Value> {
    let runtime = runtime_directory(default)?;
    if default.file_name().and_then(|name| name.to_str()) != Some("control.sock")
        || !base_checkpoint.is_absolute()
    {
        return Err(io::Error::other("invalid desktop session catalog paths"));
    }
    let checkpoint_parent = runtime_directory(base_checkpoint)?;
    let mut endpoints: std::collections::BTreeMap<_, _> = engine_sockets(runtime)
        .into_iter()
        .filter(|socket| socket.file_name().and_then(|name| name.to_str()).is_some_and(versioned_endpoint))
        .map(|socket| (socket, None))
        .collect();
    endpoints.insert(default.to_path_buf(), Some(base_checkpoint.to_path_buf()));
    let directory = checkpoint_parent.join("engines");
    let mut unavailable = 0u64;
    match fs::symlink_metadata(&directory) {
        Ok(_) => match runtime_directory(&directory.join("catalog")).and_then(fs::read_dir) {
            Ok(entries) => {
                for entry in entries {
                    let Ok(entry) = entry else { unavailable += 1; continue };
                    let file = entry.path();
                    if let Some(socket) = checkpoint_socket(&file, runtime) {
                        endpoints.insert(socket, Some(file));
                    }
                }
            }
            Err(_) => unavailable += 1,
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => unavailable += 1,
    }

    let mut sessions = Vec::new();
    for (socket, checkpoint) in endpoints {
        match query(&socket, "version") {
            Ok(version) => {
                let listed = display_version(&version).and_then(|label| {
                    let response = query(&socket, "session.list").ok()?;
                    let rows = response.as_array()?;
                    let records = rows.iter().map(|row| {
                        let id = row["id"].as_str().filter(|id| ruwac_protocol::valid_id(id, "session"))?;
                        let name: String = row["name"].as_str()?.chars().take(256).collect();
                        Some(json!({"id":id,"name":name,"size_policy":row["size_policy"],
                                   "engine":label,"engine_socket":socket,"dormant":false}))
                    }).collect::<Option<Vec<_>>>()?;
                    Some(records)
                });
                if let Some(rows) = listed { sessions.extend(rows); } else { unavailable += 1; }
            }
            Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => {
                let Some(checkpoint) = checkpoint else { continue };
                match ruwac_core::checkpoint_sessions(&checkpoint) {
                    Ok(Some(mut rows)) => {
                        let name = socket.file_name().and_then(|name| name.to_str()).unwrap_or("");
                        for row in &mut rows {
                            row["engine_socket"] = json!(socket);
                            if let Some(label) = name.strip_prefix("engine-").and_then(|name| name.strip_suffix(".sock")) {
                                row["engine"] = json!(label);
                            }
                        }
                        sessions.extend(rows);
                    }
                    Ok(None) => {}
                    Err(_) => unavailable += 1,
                }
            }
            Err(_) => unavailable += 1,
        }
    }
    sessions.sort_by(|a, b| {
        a["dormant"].as_bool().cmp(&b["dormant"].as_bool())
            .then_with(|| a["name"].as_str().cmp(&b["name"].as_str()))
            .then_with(|| a["id"].as_str().cmp(&b["id"].as_str()))
    });
    Ok(json!({"sessions":sessions,"unavailable":unavailable}))
}

fn checkpoint_socket(file: &Path, runtime: &Path) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let identity = file.file_stem()?.to_str()?;
    if file.extension()?.to_str()? != "json" || identity.is_empty() || identity.len() > 200
        || identity.len() % 2 != 0
        || !identity.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return None;
    }
    let bytes = identity.as_bytes().chunks_exact(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
        .collect::<Option<Vec<_>>>()?;
    let socket = PathBuf::from(std::ffi::OsString::from_vec(bytes));
    let name = socket.file_name()?.to_str()?;
    (versioned_endpoint(name) && socket.as_os_str() == runtime.join(name).as_os_str()).then_some(socket)
}

/// Reopen an explicit workspace session on the socket recorded in its layout.
pub fn reopen_saved_session(socket: &Path, base_checkpoint: &Path, session: &str) -> io::Result<Value> {
    if !ruwac_protocol::valid_id(session, "session") {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid saved session ID"));
    }
    runtime_directory(socket)?;
    let name = socket.file_name().and_then(|name| name.to_str()).unwrap_or("");
    if name != "control.sock" && !versioned_endpoint(name) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid saved engine endpoint"));
    }
    let listed = match query(socket, "session.list") {
        Ok(listed) => listed,
        Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => {
            let parent = base_checkpoint
                .parent()
                .filter(|_| base_checkpoint.is_absolute())
                .ok_or_else(|| io::Error::other("checkpoint needs an absolute private parent"))?;
            runtime_directory(base_checkpoint)?;
            let checkpoint = if name == "control.sock" {
                base_checkpoint.to_path_buf()
            } else {
                sibling_checkpoint(socket, &parent.join("engines"))?
            };
            runtime_directory(&checkpoint)?;
            let metadata = fs::symlink_metadata(&checkpoint)?;
            if !metadata.is_file() || metadata.uid() != unsafe { libc::geteuid() }
                || metadata.mode() & 0o777 != 0o600 || metadata.nlink() != 1
            {
                return Err(io::Error::other("unsafe saved checkpoint"));
            }
            super::startup::ensure_saved_session(socket, &checkpoint, session)?;
            query(socket, "session.list")?
        }
        Err(error) => return Err(error),
    };
    let present = listed.as_array().is_some_and(|sessions| sessions.iter().any(|row| row["id"] == session));
    if !present {
        return Err(io::Error::new(io::ErrorKind::NotFound, "saved session is unavailable on its original engine"));
    }
    Ok(json!({"socket":socket,"session":session}))
}

fn versioned_endpoint(name: &str) -> bool {
    let Some(version) = name.strip_prefix("engine-").and_then(|name| name.strip_suffix(".sock")) else {
        return false;
    };
    let core = if let Some((core, revision)) = version.split_once('m') {
        if revision.starts_with('0') || !revision.bytes().all(|byte| byte.is_ascii_digit())
            || !revision.parse::<u32>().is_ok_and(|revision| revision > 0)
        {
            return false;
        }
        core
    } else {
        version
    };
    core.split('.').all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
        && EngineVersion::parse_core(core).is_some()
}

fn serves_new_work(socket: &Path, version: EngineVersion) -> bool {
    let name = socket.file_name().and_then(|name| name.to_str()).unwrap_or("");
    // A recovered archive on an older named socket is available for its saved
    // sessions, even when the current binary was needed to read it.
    !versioned_endpoint(name) || name == format!("engine-{}.sock", version.display())
}

/// Engine for new sessions: the installed version, never by stopping work.
pub fn route_for_new_work(default: &Path) -> io::Result<PathBuf> {
    route_with_history(default, None)
}

pub fn route_for_desktop(default: &Path, history: &Path) -> io::Result<Value> {
    if default.file_name() != Some(std::ffi::OsStr::new("control.sock")) {
        return Err(io::Error::other("desktop routing requires the default engine socket"));
    }
    runtime_directory(default)?;
    let history_parent = history
        .parent()
        .filter(|_| history.is_absolute())
        .ok_or_else(|| io::Error::other("desktop history must have an absolute private parent"))?;
    private_directory(history_parent)?;

    let routed = route_with_history(default, Some(history))?;
    if routed == default {
        super::startup::ensure_with_state(default, Some(history))?;
    }
    // A sibling is started with its own history by the router. Do not start a
    // vanished listener with the default history when it closes concurrently.
    let installed = EngineVersion::installed();
    if !running_version(&routed).is_some_and(|version| version >= installed) {
        return Err(io::Error::other("the selected engine is no longer current and available"));
    }
    Ok(json!({"socket":routed}))
}

fn route_with_history(default: &Path, desktop_history: Option<&Path>) -> io::Result<PathBuf> {
    let own = EngineVersion::installed();
    let Ok(directory) = runtime_directory(default) else {
        // First run: the default directory does not exist yet.
        return Ok(default.to_path_buf());
    };
    let recorded = read_route(directory, route_file());
    let mut candidates: Vec<PathBuf> = recorded.into_iter().chain([default.to_path_buf()]).collect();
    if own.mac_revision.is_some() {
        // A separate Mac GUI can start a newer revision before it is recorded
        // as the default route. Prefer the newest already-running engine.
        for socket in engine_sockets(directory) {
            if !candidates.contains(&socket) {
                candidates.push(socket);
            }
        }
    }
    if let Some((socket, version)) = candidates
        .into_iter()
        .filter_map(|socket| running_version(&socket).map(|version| (socket, version)))
        .filter(|(socket, version)| *version >= own && serves_new_work(socket, *version))
        .reduce(|first, second| if first.1 >= second.1 { first } else { second })
    {
        return route_to_running_engine(directory, &socket, version);
    }
    let Some(default_version) = running_version(default) else {
        write_route(directory, default, own)?;
        return Ok(default.to_path_buf());
    };
    // Retire the default in place only when no desktop endpoint is present.
    // The daemon checks for live terminals and attachments atomically.
    if default_version.core < own.core
        && desktop_endpoint_absent(default)
        && describe_engine(default)["safe_stop"] == true
        && call(default, "daemon.stopIfIdle", json!({})).is_ok()
    {
        wait_until_stopped(default);
        // Never leave the default without an engine after retiring one.
        super::startup::ensure_with_state(default, desktop_history)?;
        return route_to_running_engine(directory, default, own);
    }
    // Start an independent installed engine when the existing one is preserved.
    let separate = match desktop_history {
        Some(history) => start_separate_in(default, || {
            history
                .parent()
                .map(|directory| directory.join("engines"))
                .ok_or_else(|| io::Error::other("desktop history parent missing"))
        })?,
        None => start_separate(default)?,
    };
    let socket = std::path::PathBuf::from(
        separate["engine"]["socket"]
            .as_str()
            .ok_or_else(|| io::Error::other("separate engine socket missing"))?,
    );
    route_to_running_engine(directory, &socket, own)
}

fn route_to_running_engine(directory: &Path, socket: &Path, version: EngineVersion) -> io::Result<PathBuf> {
    write_route(directory, socket, version)?;
    for other in engine_sockets(directory) {
        if other != socket
            && desktop_endpoint_absent(&other)
            && let Some(old_version) = running_version(&other)
            && version > old_version
        {
            // Older daemons reject the unknown method. The expected version
            // protects a newer daemon that may have reused the same socket.
            let _ = call(
                &other,
                "daemon.stopIfEmpty",
                json!({"expected_version":old_version.package(),"expected_mac_port_revision":old_version.mac_revision}),
            );
        }
    }
    Ok(socket.to_path_buf())
}

fn wait_until_stopped(socket: &Path) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline && running_version(socket).is_some() {
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Engines (in lookup order) that may hold an existing named session.
pub fn lookup_order(default: &Path) -> Vec<std::path::PathBuf> {
    let route = current_route(default);
    let mut order = vec![route.clone()];
    if let Ok(directory) = runtime_directory(default) {
        for socket in std::iter::once(default.to_path_buf()).chain(engine_sockets(directory)) {
            if !order.contains(&socket) {
                order.push(socket);
            }
        }
    }
    order
}

fn installed_rpm() -> Value {
    std::process::Command::new("rpm")
        .args(["-q", "--qf", "%{VERSION}-%{RELEASE}", "ruwac"])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map_or(Value::Null, Value::from)
}

fn path_cli() -> Value {
    std::env::var_os("PATH")
        .and_then(|path| {
            std::env::split_paths(&path)
                .map(|d| d.join("ruwac"))
                .find(|c| c.is_file())
        })
        .map_or(Value::Null, |p| json!(p))
}

#[cfg(target_os = "linux")]
fn running_guis() -> Vec<Value> {
    let uid = unsafe { libc::geteuid() };
    let mut out = Vec::new();
    for entry in fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        if fs::metadata(entry.path()).map(|m| m.uid()).ok() != Some(uid) {
            continue;
        }
        let (binary, replaced) = executable(pid);
        if !binary
            .as_deref()
            .is_some_and(|b| b.ends_with("/ruwac-desktop"))
        {
            continue;
        }
        let argv = fs::read(entry.path().join("cmdline")).unwrap_or_default();
        let args: Vec<String> = argv
            .split(|b| *b == 0)
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect();
        let socket = args
            .iter()
            .position(|a| a == "--socket")
            .and_then(|i| args.get(i + 1).cloned());
        let version = socket
            .as_deref()
            .and_then(|path| gui_version(Path::new(path), pid));
        out.push(
            json!({"pid":pid,"version":version,"socket":socket,"binary":binary,
            "binary_replaced_on_disk":replaced}),
        );
    }
    out
}

#[cfg(target_os = "macos")]
fn running_guis() -> Vec<Value> {
    Vec::new()
}

/// Complete, read-only machine view for `ruwac engine status`.
pub fn inventory(default: &Path) -> io::Result<Value> {
    let own = EngineVersion::installed();
    let installed = own.display();
    let directory = runtime_directory(default).ok();
    let engines = directory
        .map(engine_sockets)
        .unwrap_or_default()
        .iter()
        .map(|s| describe_engine(s))
        .filter(|e| e["running"] == true)
        .collect::<Vec<_>>();
    let route = current_route(default);
    let route_engine = engines.iter().find(|engine| engine["socket"] == json!(route));
    let route_version = route_engine.and_then(|engine| engine["version"].as_str());
    let route_port = route_engine.and_then(|engine| engine["port"].as_str());
    let preserved = engines
        .iter()
        .filter(|e| e["port"] != json!(installed) && e["socket"] != json!(route))
        .count();
    let summary = match (route_port, preserved) {
        (Some(v), 0) if v == installed => "All engines run the installed version.".to_owned(),
        (Some(v), n) if v == installed => format!(
            "New sessions use the installed engine {installed}. {n} older engine(s) are preserved with their terminals; they are never stopped while programs run."
        ),
        (Some(v), _) => format!(
            "New sessions currently use engine {v}; the next new session starts the installed engine {installed} without stopping existing terminals."
        ),
        (None, _) => {
            format!("No engine is running; the next session starts the installed engine {installed}.")
        }
    };
    Ok(json!({
        "invoking_cli":{"version":own.package(),"port":installed,"path":std::env::current_exe().ok()},
        "path_cli":path_cli(),
        "installed_rpm":installed_rpm(),
        "default_socket":default,
        "route_for_new_sessions":route,
        "route_engine":route_version,
        "route_port":route_port,
        "engines":engines,
        "guis":running_guis(),
        "summary":summary,
    }))
}

/// Explicit stop of one engine. Safe engines refuse while anything runs.
/// Legacy engines (before safe stop) require the caller to name the engine PID
/// and are re-checked for live terminals immediately before stopping.
pub fn stop(socket: &Path, legacy_confirm_pid: Option<u32>) -> io::Result<Value> {
    let engine = describe_engine(socket);
    if engine["running"] != true {
        return Ok(json!({"socket":socket,"running":false,"stopped":false}));
    }
    if engine["safe_stop"] == true {
        let result = call(socket, "daemon.stopIfIdle", json!({}))?;
        wait_until_stopped(socket);
        return Ok(json!({"socket":socket,"engine":engine,"result":result}));
    }
    let pid = engine["pid"].as_u64().map(|p| p as u32);
    if legacy_confirm_pid.is_none() || legacy_confirm_pid != pid {
        return Err(io::Error::other(format!(
            "engine {} predates safe stop. If it runs no programs you may stop it explicitly with: ruwac --socket {} engine stop --legacy-confirm {}",
            engine["version"].as_str().unwrap_or("unknown"),
            socket.display(),
            pid.map_or("PID".into(), |p| p.to_string())
        )));
    }
    let fresh = describe_engine(socket);
    if fresh["live_terminals"] != 0 || fresh["attached_clients"].as_u64().unwrap_or(1) != 0 {
        return Err(io::Error::other(format!(
            "engine not stopped: {} live terminal(s), {} attached client(s)",
            fresh["live_terminals"], fresh["attached_clients"]
        )));
    }
    let result = call(socket, "daemon.stop", json!({}))?;
    wait_until_stopped(socket);
    Ok(json!({"socket":socket,"engine":fresh,"result":result,"legacy":true}))
}

/// Concise terminal rendering of `inventory` for `ruwac engine status`.
pub fn human(machine: &Value) -> String {
    let text = |v: &Value| v.as_str().map_or("—".to_owned(), str::to_owned);
    let mut out = String::from("RUWAC on this machine\n");
    out.push_str(&format!(
        "  Installed RPM     {}\n",
        text(&machine["installed_rpm"])
    ));
    out.push_str(&format!(
        "  This CLI          {}  {}\n",
        text(&machine["invoking_cli"]["port"]),
        text(&machine["invoking_cli"]["path"])
    ));
    for engine in machine["engines"].as_array().into_iter().flatten() {
        let role = if engine["socket"] == machine["route_for_new_sessions"] {
            "new sessions"
        } else {
            "preserved"
        };
        out.push_str(&format!(
            "  Engine {:<10} {:<12} {} session(s) · {} live · {} ended · {} client(s) · pid {}{}\n    Socket {}\n",
            text(&engine["port"]),
            role,
            engine["sessions"],
            engine["live_terminals"],
            engine["ended_terminals"],
            engine["attached_clients"].as_u64().unwrap_or(0),
            engine["pid"],
            if engine["binary_replaced_on_disk"] == true {
                " · binary updated on disk"
            } else {
                ""
            },
            text(&engine["socket"])
        ));
    }
    for gui in machine["guis"].as_array().into_iter().flatten() {
        out.push_str(&format!(
            "  GUI {:<10} pid {:<9} {}{}\n",
            gui["version"].as_str().unwrap_or("unknown"),
            gui["pid"],
            text(&gui["socket"]),
            if gui["binary_replaced_on_disk"] == true {
                " · reopen to load the update"
            } else {
                ""
            }
        ));
    }
    out.push_str(&format!("  {}", text(&machine["summary"])));
    out
}

pub const PACKAGE_UPDATE: &str = "/usr/libexec/ruwac/package-update";

pub fn package_update_supported() -> bool {
    std::env::current_exe().is_ok_and(|exe| ruwac_protocol::distribution_installation(&exe))
        && std::path::Path::new(PACKAGE_UPDATE).is_file()
}

pub fn update_check_result(output: std::process::Output) -> io::Result<Value> {
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(if detail.trim().is_empty() {
            "Fedora package check failed".to_owned()
        } else {
            detail.trim().to_owned()
        }));
    }
    let text = std::str::from_utf8(&output.stdout).map_err(io::Error::other)?;
    let mut packages = serde_json::Map::new();
    for line in text.lines() {
        let (name, version) = line
            .split_once(' ')
            .filter(|(name, version)| {
                matches!(*name, "ruwac" | "ruwac-desktop") && package_version(version)
            })
            .ok_or_else(|| io::Error::other("Invalid Fedora package result"))?;
        if packages.insert(name.into(), json!(version)).is_some() {
            return Err(io::Error::other("Duplicate Fedora package result"));
        }
    }
    Ok(json!({"packages": packages}))
}

fn package_version(version: &str) -> bool {
    version.len() <= 128
        && version.bytes().next().is_some_and(|b| b.is_ascii_digit())
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_+~^:".contains(&b))
}

pub fn check_human(report: &Value) -> io::Result<String> {
    let packages = report["packages"]
        .as_object()
        .filter(|packages| {
            packages.iter().all(|(name, version)| {
                matches!(name.as_str(), "ruwac" | "ruwac-desktop")
                    && version.as_str().is_some_and(package_version)
            })
        })
        .ok_or_else(|| io::Error::other("Invalid Fedora package result"))?;
    if packages.is_empty() {
        return Ok("The Fedora COPR has no newer RUWAC packages for this installation.".into());
    }
    let mut message = "Available from the Fedora COPR".to_owned();
    for (name, version) in packages {
        message.push_str(&format!(
            "\n  {name} {}",
            version.as_str().unwrap_or_default()
        ));
    }
    Ok(message)
}

/// Package-update status (fleet timer) plus whether engines still run an older
/// version than the installed package. Read-only; works without a GUI.
pub fn update_status(default: &Path) -> Value {
    let path = std::env::var_os("RUWAC_PKGUPDATE_STATUS")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| "/var/lib/ruwac/package-update.json".into());
    let last = fs::read(&path)
        .ok()
        .filter(|b| b.len() < 16 * 1024)
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .unwrap_or(Value::Null);
    let timer = std::process::Command::new("systemctl")
        .args([
            "show",
            "--property=UnitFileState,ActiveState,NextElapseUSecRealtime,LastTriggerUSec",
            "ruwac-package-update.timer",
        ])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .filter_map(|l| l.split_once('='))
                .map(|(k, v)| (k.to_owned(), json!(v)))
                .collect::<serde_json::Map<_, _>>()
        })
        .map_or(Value::Null, Value::Object);
    let ring = fs::read_to_string("/etc/ruwac/update.conf")
        .ok()
        .and_then(|t| {
            t.lines()
                .find_map(|l| l.strip_prefix("RING=").map(str::to_owned))
        });
    let installed = installed_rpm();
    let supports_package_update = package_update_supported();
    let installed_version = installed
        .as_str()
        .and_then(|v| v.split('-').next())
        .map(str::to_owned);
    let machine = inventory(default).unwrap_or(Value::Null);
    let older = machine["engines"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|e| installed_version.as_deref().is_some_and(|v| e["version"] != json!(v)))
        .map(|e| json!({"version":e["version"],"live_terminals":e["live_terminals"],"socket":e["socket"]}))
        .collect::<Vec<_>>();
    json!({
        "installed_rpm":installed,
        "automatic":timer["UnitFileState"] == "enabled",
        "manual_apply":supports_package_update,
        "manual_check":supports_package_update,
        "ring":ring,
        "timer":timer,
        "last":last,
        "engines_on_older_version":older,
        "machine":machine,
    })
}

pub fn update_human(report: &Value) -> String {
    let text = |v: &Value| v.as_str().map_or("—".to_owned(), str::to_owned);
    let mut out = format!("Installed RPM      {}\n", text(&report["installed_rpm"]));
    out.push_str(&format!(
        "Automatic updates  {}{}\n",
        if report["automatic"] == true {
            "enabled"
        } else {
            "not enabled (run /usr/libexec/ruwac/fleet-setup)"
        },
        report["ring"]
            .as_str()
            .map_or(String::new(), |r| format!(" · {r} ring"))
    ));
    if let Some(next) = report["timer"]["NextElapseUSecRealtime"]
        .as_str()
        .filter(|n| !n.is_empty())
    {
        out.push_str(&format!("Next check         {next}\n"));
    }
    if report["last"].is_object() {
        out.push_str(&format!(
            "Last check         {} · {} · {}\n",
            text(&report["last"]["checked_at"]),
            text(&report["last"]["result"]),
            text(&report["last"]["detail"])
        ));
        if let Some(available) = report["last"]["available"]
            .as_str()
            .filter(|v| !v.is_empty())
        {
            out.push_str(&format!("Last available     {available}\n"));
        }
    }
    for e in report["engines_on_older_version"]
        .as_array()
        .into_iter()
        .flatten()
    {
        out.push_str(&format!(
            "Engine {} still serves {} running terminal(s).\n",
            text(&e["version"]),
            e["live_terminals"]
        ));
    }
    if report["machine"].is_object() {
        out.push('\n');
        out.push_str(&human(&report["machine"]));
    }
    out.trim_end().to_owned()
}

#[cfg(test)]
mod port_tests {
    use super::*;

    #[test]
    fn finds_only_checkpoint_names_for_this_runtime() {
        let runtime = Path::new("/private/tmp/ruwac-catalog-test");
        let state = Path::new("/private/tmp/ruwac-catalog-state");
        let socket = runtime.join("engine-0.4.91m2.sock");
        let file = sibling_checkpoint(&socket, state).unwrap();
        assert_eq!(checkpoint_socket(&file, runtime), Some(socket));
        for path in [
            "/private/tmp/ruwac-catalog-test/./engine-0.4.91m2.sock",
            "/private/tmp/ruwac-catalog-test2/engine-0.4.91m2.sock",
            "/private/tmp/ruwac-catalog-test/engine-0.4.91m02.sock",
        ] {
            let file = sibling_checkpoint(Path::new(path), state).unwrap();
            assert!(checkpoint_socket(&file, runtime).is_none());
        }
    }

    #[test]
    fn orders_mac_revisions_numerically_within_the_upstream_version() {
        let reply = |package| json!({"name":"ruwac","protocol":0,"package":package});
        let legacy = EngineVersion::from_reply(&reply("0.4.91")).unwrap();
        let mut updated = reply("0.4.91");
        updated["mac_port_revision"] = json!(9);
        let ninth = EngineVersion::from_reply(&updated).unwrap();
        updated["mac_port_revision"] = json!(10);
        let tenth = EngineVersion::from_reply(&updated).unwrap();
        assert!(legacy < ninth && ninth < tenth);
        assert_eq!(tenth.display(), "0.4.91m10");
        assert!(tenth < EngineVersion::from_reply(&reply("0.4.92")).unwrap());
        updated["mac_port_revision"] = json!(0);
        assert!(EngineVersion::from_reply(&updated).is_none());
        updated["mac_port_revision"] = json!("10");
        assert!(EngineVersion::from_reply(&updated).is_none());
    }
}
