//! Interactive replacement of one explicitly selected engine.
use crate::{
    engine::{call_on_stream, stream_pid},
    startup,
};
use ruwac_protocol::{RESTART_PREVIEW, STOP_CONFIRMED, TERMINAL_CHECKPOINT_SCHEMA_MAX, valid_id};
use serde_json::{Value, json};
use std::{
    io::{self, BufRead, IsTerminal, Read, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

fn control(socket: &Path) -> io::Result<UnixStream> {
    let stream = startup::connect(socket)?;
    stream.set_read_timeout(Some(Duration::from_secs(12)))?;
    stream.set_write_timeout(Some(Duration::from_secs(3)))?;
    Ok(stream)
}

fn rows(value: &Value) -> io::Result<&[Value]> {
    value
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| io::Error::other("Invalid restart impact list"))
}

fn identifier<'a>(value: &'a Value, kind: &str) -> io::Result<&'a str> {
    value
        .as_str()
        .filter(|value| valid_id(value, kind))
        .ok_or_else(|| io::Error::other("Invalid identity in the restart impact"))
}

struct SessionImpact<'a> {
    id: &'a str,
    panes: Vec<&'a str>,
}

fn print_impact(preview: &Value, mut output: impl Write) -> io::Result<Vec<SessionImpact<'_>>> {
    let mut affected = Vec::new();
    for session in rows(&preview["sessions"])? {
        let session_id = identifier(&session["id"], "session")?;
        let mut panes = Vec::new();
        writeln!(
            output,
            "  Session {:?} ({session_id})",
            session["name"].as_str().unwrap_or("")
        )?;
        for window in rows(&session["windows"])? {
            let window_id = identifier(&window["id"], "window")?;
            writeln!(
                output,
                "    Window {:?} ({window_id})",
                window["name"].as_str().unwrap_or("")
            )?;
            for pane in rows(&window["panes"])? {
                let pane_id = identifier(&pane["id"], "pane")?;
                panes.push(pane_id);
                if pane["pid"].is_null() {
                    writeln!(output, "      {pane_id} (ended)")?;
                } else {
                    let pid = pane["pid"]
                        .as_u64()
                        .ok_or_else(|| io::Error::other("Invalid PTY PID"))?;
                    if pid == u64::try_from(unsafe { libc::getsid(0) }).unwrap_or(0) {
                        return Err(io::Error::other(
                            "Run restart from a terminal outside the selected engine",
                        ));
                    }
                    writeln!(output, "      {pane_id} (PTY PID {pid})")?;
                }
            }
        }
        affected.push(SessionImpact {
            id: session_id,
            panes,
        });
    }
    for client in rows(&preview["clients"])? {
        let client_id = identifier(&client["id"], "client")?;
        let session_id = identifier(&client["session"], "session")?;
        writeln!(output, "  Attached client {client_id} ({session_id})")?;
    }
    Ok(affected)
}

fn wait_for_release(socket: &Path, old_pid: u32) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match startup::connect(socket) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => (),
            Ok(stream) if stream_pid(&stream) == Some(old_pid) => (),
            Ok(_) => {
                return Err(io::Error::other(
                    "The selected socket now belongs to another engine",
                ));
            }
            Err(error) => return Err(error),
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(
                "The selected engine did not release its socket",
            ));
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn replace(
    socket: &Path,
    path: &Path,
    old_pid: u32,
    affected: &[SessionImpact<'_>],
) -> io::Result<u32> {
    wait_for_release(socket, old_pid)?;
    if !startup::ensure_with_state(socket, Some(path))? {
        return Err(io::Error::other(
            "Another launcher opened the socket during the restart",
        ));
    }
    let mut stream = control(socket)?;
    let pid = stream_pid(&stream)
        .filter(|pid| *pid != old_pid)
        .ok_or_else(|| io::Error::other("Replacement engine PID could not be verified"))?;
    let version = call_on_stream(&mut stream, "version", json!({}))?;
    if version["name"] != "ruwac" || version["package"] != env!("CARGO_PKG_VERSION") {
        return Err(io::Error::other(
            "Replacement engine version did not match the installed CLI",
        ));
    }
    for impact in affected {
        let restored = call_on_stream(&mut stream, "pane.list", json!({"session": impact.id}))?;
        for expected in &impact.panes {
            if !rows(&restored)?.iter().any(|pane| {
                pane["id"] == *expected
                    && pane["ended"] == true
                    && pane["restored"] == true
                    && pane["pid"].is_null()
            }) {
                return Err(io::Error::other(
                    "Replacement engine did not report all expected ended panes",
                ));
            }
        }
    }
    Ok(pid)
}

#[cfg(target_os = "linux")]
fn verify_installed_executable() -> io::Result<()> {
    use std::{fs, os::unix::fs::MetadataExt};

    let running = fs::metadata("/proc/self/exe")?;
    let installed = fs::metadata(std::env::current_exe()?)?;
    if (running.dev(), running.ino()) != (installed.dev(), installed.ino()) {
        return Err(io::Error::other(
            "The CLI executable changed. Run the installed CLI again.",
        ));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn verify_installed_executable() -> io::Result<()> {
    Err(io::Error::other("Use engine activate to open the installed Mac engine and keep existing sessions."))
}

pub(crate) fn require_terminal() -> io::Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(io::Error::other(
            "Confirmed engine restart requires an interactive terminal",
        ));
    }
    Ok(())
}

pub(crate) fn interactive(socket: &Path) -> io::Result<()> {
    require_terminal()?;
    let result = run(socket, |description, phrase, _| {
        let mut output = io::stdout().lock();
        write!(
            output,
            "{description}Type {phrase:?} to confirm, or press Enter to cancel: "
        )?;
        output.flush()?;
        drop(output);
        confirmed(phrase)
    })?;
    println!(
        "{}",
        result.as_deref().unwrap_or("Engine restart cancelled.")
    );
    Ok(())
}

pub(crate) fn desktop_pipe(socket: &Path) -> io::Result<()> {
    if io::stdin().is_terminal() || io::stdout().is_terminal() {
        return Err(io::Error::other(
            "Desktop restart expects private subprocess pipes",
        ));
    }
    let result = run(socket, |description, phrase, expires_in_seconds| {
        let mut output = io::stdout().lock();
        writeln!(
            output,
            "{}",
            json!({"preview": description, "phrase": phrase,
            "expires_in_seconds": expires_in_seconds})
        )?;
        output.flush()?;
        drop(output);
        confirmed(phrase)
    })?;
    println!("{}", json!({"result": result}));
    Ok(())
}

fn confirmed(phrase: &str) -> io::Result<bool> {
    let mut answer = String::new();
    io::stdin().lock().take(128).read_line(&mut answer)?;
    Ok(answer.ends_with('\n') && answer.trim_end_matches(['\r', '\n']) == phrase)
}

fn run(
    socket: &Path,
    confirm: impl FnOnce(&str, &str, u64) -> io::Result<bool>,
) -> io::Result<Option<String>> {
    if !socket.is_absolute() {
        return Err(io::Error::other(
            "Select an absolute socket from engine show",
        ));
    }
    verify_installed_executable()?;
    let mut stream = control(socket)?;
    let old_pid =
        stream_pid(&stream).ok_or_else(|| io::Error::other("Engine peer PID unavailable"))?;
    if let Some(parent) = std::env::var_os("RUWAC_SOCKET") {
        let parent = PathBuf::from(parent);
        if parent == socket
            || startup::connect(&parent)
                .ok()
                .and_then(|stream| stream_pid(&stream))
                == Some(old_pid)
        {
            return Err(io::Error::other(
                "Run restart from a terminal outside the selected engine",
            ));
        }
    }
    let supports = call_on_stream(&mut stream, "capabilities", json!({}))?;
    if supports["confirmed_restart"] != true {
        return Err(io::Error::other(
            "This engine cannot confirm a busy restart. Finish its work, detach its clients, and use engine stop.",
        ));
    }
    let preview = call_on_stream(&mut stream, RESTART_PREVIEW, json!({}))?;
    if preview["pid"] != old_pid
        || !preview["checkpoint"]["max_schema"]
            .as_u64()
            .is_some_and(|schema| (1..=u64::from(TERMINAL_CHECKPOINT_SCHEMA_MAX)).contains(&schema))
    {
        return Err(io::Error::other(
            "Engine identity or checkpoint compatibility could not be verified",
        ));
    }
    let path = preview["checkpoint"]["path"]
        .as_str()
        .map(Path::new)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| io::Error::other("Engine did not report an absolute checkpoint path"))?;
    let confirmation = identifier(&preview["confirmation"], "restart")?;
    let mut output = Vec::new();
    writeln!(output, "Restart engine PID {old_pid} at {socket:?}")?;
    writeln!(
        output,
        "Engine {:?} → {}",
        preview["version"].as_str().unwrap_or("unknown"),
        env!("CARGO_PKG_VERSION")
    )?;
    writeln!(
        output,
        "Live PTYs will end and listed clients will disconnect. Saved history will reopen read-only."
    )?;
    let affected = print_impact(&preview, &mut output)?;
    let phrase = format!("restart {old_pid}");
    let description = String::from_utf8(output).map_err(io::Error::other)?;
    let expires_in = preview["expires_in_seconds"]
        .as_u64()
        .filter(|seconds| (1..=60).contains(seconds))
        .ok_or_else(|| io::Error::other("Invalid restart preview expiry"))?;
    if !confirm(&description, &phrase, expires_in)? {
        return Ok(None);
    }
    verify_installed_executable()?;
    if stream_pid(&startup::connect(socket)?) != Some(old_pid) {
        return Err(io::Error::other(
            "The selected engine changed before confirmation",
        ));
    }
    if call_on_stream(
        &mut stream,
        STOP_CONFIRMED,
        json!({"confirmation": confirmation}),
    )?["stopped"]
        != true
    {
        return Err(io::Error::other("Engine did not confirm shutdown"));
    }
    drop(stream);
    let pid = replace(socket, path, old_pid, &affected).map_err(|error| io::Error::other(format!(
        "Engine stopped but replacement verification failed: {error}. The checkpoint is {path:?}. Retry `ruwac --socket SOCKET start` with RUWAC_STATE_FILE set to that checkpoint when the socket is free."
    )))?;
    Ok(Some(format!(
        "Engine PID {pid} is running RUWAC {}. Recovered {} ended session(s).",
        env!("CARGO_PKG_VERSION"),
        affected.len()
    )))
}
