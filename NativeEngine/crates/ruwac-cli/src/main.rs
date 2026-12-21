mod cleanup;
mod doctor;
mod engine;
mod flags;
mod image;
mod image_transfer;
#[cfg(target_os = "macos")]
mod mac_desktop;
mod nested_image;
mod multiplexer;
mod remote;
mod restart;
mod ssh_image_view;
mod startup;
mod workspace_api;
use ruwac_protocol::{Request, read_frame, request, write_frame};
use serde_json::{Value, json};
use std::{
    io::{self, IsTerminal, Read},
    path::PathBuf,
    time::Duration,
};
fn rpc(socket: &std::path::Path, r: &Request) -> io::Result<Value> {
    let mut s = startup::connect(socket)?;
    s.set_read_timeout(Some(Duration::from_secs(65)))?;
    s.set_write_timeout(Some(Duration::from_secs(10)))?;
    write_frame(&mut s, r)?;
    let v = read_frame(&mut s)?;
    if v["version"] != 0 || v["id"] != r.id {
        return Err(io::Error::other("daemon protocol/correlation rejected"));
    }
    if v.get("error").is_some() {
        println!("{}", v);
        return Err(io::Error::other("request failed"));
    }
    Ok(v)
}
// Older live daemons are preserved: discover their schema before invoking a new method.
fn describe(call: impl Fn(&Request) -> io::Result<Value>) -> io::Result<Value> {
    let schema = call(&request("schema", json!({})))?;
    let methods = schema["result"]["methods"]
        .as_array()
        .ok_or_else(|| io::Error::other("daemon discovery schema rejected"))?;
    if methods.iter().any(|m| m == "describe") {
        return call(&request("describe", json!({})));
    }
    let capabilities = call(&request("capabilities", json!({})))?;
    let version = call(&request("version", json!({})))?;
    Ok(
        json!({"version":0,"id":ruwac_protocol::id("request"),"result":{"protocol":0,"native_describe":false,"schema":schema["result"],"capabilities":capabilities["result"],"version":version["result"],"transport":{"local":"same-UID authenticated Unix socket","remote":"authenticated OpenSSH CLI --host","gui":"independent optional service"}}}),
    )
}
fn session_listing(reply: &Value) -> io::Result<String> {
    let sessions = reply["result"]
        .as_array()
        .ok_or_else(|| io::Error::other("invalid session list"))?;
    if sessions.is_empty() {
        return Ok("No RUWAC sessions. Create one with: ruwac -S NAME".into());
    }
    let mut rows: Vec<_> = sessions.iter().collect();
    rows.sort_by_key(|row| row["name"].as_str().unwrap_or(""));
    let mut out = String::from("NAME                 WINDOWS  STATE     SESSION ID\n");
    for row in rows {
        let name: String = row["name"]
            .as_str()
            .unwrap_or("?")
            .chars()
            .filter(|c| !c.is_control())
            .take(40)
            .collect();
        let id: String = row["id"]
            .as_str()
            .unwrap_or("?")
            .chars()
            .filter(|c| !c.is_control())
            .collect();
        let windows = row["windows"].as_array().map_or(0, Vec::len);
        let state = if row["ended"] == true {
            "dead"
        } else if row["restored"] == true {
            "restored"
        } else {
            "running"
        };
        out.push_str(&format!("{name:<20} {windows:>7}  {state:<8}  {id}\n"));
    }
    Ok(out)
}
/// Conventional short forms for existing commands.
fn alias(command: &str) -> Option<&'static str> {
    Some(match command {
        "-v" | "-V" => "--version",
        "-h" | "-?" => "--help",
        "ls" | "list" | "-l" | "--list" => "-ls",
        "kill" | "-k" => "kill-session",
        "new" => "-S",
        _ => return None,
    })
}

#[cfg(test)]
mod viewer_option_tests {
    use super::*;
    #[test]
    fn viewer_options_are_explicit_and_duplicate_or_wrong_targets_fail() {
        let sid = "session_0123456789abcdef0123456789abcdef";
        let args = |values: &[&str]| values.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            attach_options(&args(&["--viewer", "--session", sid])).unwrap(),
            (sid, None, true)
        );
        assert_eq!(
            attach_options(&args(&["--session", sid])).unwrap(),
            (sid, None, false)
        );
        for bad in [
            args(&["--viewer"]),
            args(&["--session", sid, "--viewer", "--viewer"]),
            args(&["--session", "window_0123456789abcdef0123456789abcdef"]),
            args(&["--session", sid, "--window"]),
        ] {
            assert!(attach_options(&bad).is_err());
        }
        let mut short = args(&["attach", "-s", sid, "-O"]);
        flags::normalize(&mut short);
        assert_eq!(attach_options(&short[1..]).unwrap(), (sid, None, true));
    }
}

fn attach_options(args: &[String]) -> io::Result<(&str, Option<&str>, bool)> {
    let mut session = None;
    let mut window = None;
    let mut viewer = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--viewer" if !viewer => {
                viewer = true;
                i += 1;
            }
            "--session" if session.is_none() && i + 1 < args.len() => {
                session = Some(args[i + 1].as_str());
                i += 2;
            }
            "--window" if window.is_none() && i + 1 < args.len() => {
                window = Some(args[i + 1].as_str());
                i += 2;
            }
            _ => {
                return Err(io::Error::other(
                    "attach --session session_ID [--window window_ID] [--viewer (-O)]",
                ));
            }
        }
    }
    let session = session
        .filter(|s| ruwac_protocol::valid_id(s, "session"))
        .ok_or_else(|| io::Error::other("attach requires a valid --session ID"))?;
    if window.is_some_and(|w| !ruwac_protocol::valid_id(w, "window")) {
        return Err(io::Error::other("attach requires a valid --window ID"));
    }
    Ok((session, window, viewer))
}

fn main() {
    if let Err(e) = run() {
        eprintln!("ruwac: {e}");
        std::process::exit(1)
    }
}

fn named_request(a: &[String]) -> io::Result<Request> {
    let failure = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid or missing explicit target/options; use --help",
        )
    };
    if a.len() < 2 {
        return Err(failure());
    }
    let method = match (a[0].as_str(), a[1].as_str()) {
        ("session", "create") => "session.create",
        ("session", "list") => "session.list",
        ("window", "create") => "window.create",
        ("window", "list") => "window.list",
        ("window", "rename") => "window.rename",
        ("window", "select") => "window.select",
        ("pane", "select") => "pane.select",
        ("pane", "close") => "pane.close",
        ("buffer", "set") => "buffer.set",
        ("buffer", "show") => "buffer.get",
        ("buffer", "paste") => "buffer.paste",
        ("pane", "list") => "pane.list",
        ("pane", "send-text") => "pane.sendText",
        ("pane", "send-key") => "pane.sendKey",
        ("pane", "capture") => "pane.capture",
        ("pane", "wait") => "pane.wait",
        ("pane", "split") => "pane.create",
        _ => return Err(failure()),
    };
    let allowed: &[&str] = match method {
        "session.create" => &["--name", "--size-policy"],
        "session.list" => &[],
        "window.create" | "window.list" | "pane.list" => &["--session"],
        "pane.sendText" => &["--id", "--text", "--file"],
        "window.rename" => &["--window", "--name"],
        "window.select" => &["--window"],
        "pane.select" | "pane.close" | "buffer.paste" => &["--id"],
        "buffer.set" => &["--session", "--text", "--file"],
        "buffer.get" => &["--session"],
        "pane.sendKey" => &["--id", "--key"],
        "pane.capture" => &["--id", "--lines", "--buffer"],
        "pane.wait" => &["--id", "--contains", "--timeout-ms"],
        "pane.create" => &["--window"],
        _ => &[],
    };
    let mut options = std::collections::HashMap::new();
    let mut i = 2;
    while i < a.len() {
        if a[i] == "--json" || (a[i] == "--detach" && method == "session.create") {
            i += 1;
            continue;
        }
        if !allowed.contains(&a[i].as_str())
            || i + 1 >= a.len()
            || options.insert(a[i].as_str(), a[i + 1].as_str()).is_some()
        {
            return Err(failure());
        }
        i += 2;
    }
    let required = |k: &str| options.get(k).copied().ok_or_else(failure);
    let mut params = json!({});
    for (flag, key) in [
        ("--session", "session"),
        ("--id", "pane"),
        ("--window", "window"),
        ("--name", "name"),
        ("--key", "key"),
        ("--contains", "contains"),
    ] {
        if allowed.contains(&flag) {
            params[key] = json!(required(flag)?);
        }
    }
    if let Some(policy) = options.get("--size-policy") {
        if !matches!(*policy, "legacy_minimum" | "controller_owned") {
            return Err(failure());
        }
        params["size_policy"] = json!(policy);
    }
    for (flag, key) in [("--lines", "lines"), ("--timeout-ms", "timeout_ms")] {
        if let Some(value) = options.get(flag) {
            params[key] = json!(value.parse::<u64>().map_err(|_| failure())?);
        }
    }
    if let Some(value) = options.get("--buffer") {
        if !matches!(*value, "active" | "primary") {
            return Err(failure());
        }
        params["buffer"] = json!(value);
    }
    if matches!(method, "pane.sendText" | "buffer.set") {
        params["text"] = match (options.get("--text"), options.get("--file")) {
            (Some(text), None) => json!(text),
            (None, Some(path)) => {
                let mut bytes = Vec::new();
                std::fs::File::open(path)?
                    .take((ruwac_protocol::MAX_TEXT + 1) as u64)
                    .read_to_end(&mut bytes)?;
                if bytes.len() > ruwac_protocol::MAX_TEXT {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "text exceeds 256 KiB",
                    ));
                }
                json!(String::from_utf8(bytes).map_err(|_| failure())?)
            }
            _ => return Err(failure()),
        };
    }
    Ok(request(method, params))
}

#[cfg(test)]
mod buffer_control_tests {
    use super::*;
    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|s| s.to_string()).collect()
    }
    #[test]
    fn new_native_controls_require_targets_and_preserve_flag_like_text() {
        assert!(named_request(&args(&["buffer", "paste"])).is_err());
        assert!(named_request(&args(&["window", "rename", "--window", "w"])).is_err());
        assert!(
            named_request(&args(&[
                "buffer",
                "set",
                "--session",
                "s",
                "--text",
                "x",
                "--file",
                "not-opened"
            ]))
            .is_err()
        );
        let mut a = args(&["buffer", "set", "-s", "session_fixture", "-t", "-h"]);
        flags::normalize(&mut a);
        let q = named_request(&a).unwrap();
        assert_eq!(q.method, "buffer.set");
        assert_eq!(q.params["text"], "-h");
        assert_eq!(
            named_request(&args(&["window", "select", "--window", "window_fixture"]))
                .unwrap()
                .params["window"],
            "window_fixture"
        );
    }
}

fn job_request(args: &[String]) -> io::Result<Request> {
    let bad = || {
        io::Error::other(
            "job list [--session ID] [--query TEXT] [--offset N] [--limit N] | job query --id pane_ID [--json]",
        )
    };
    let verb = args.first().ok_or_else(bad)?;
    let mut params = json!({});
    let mut i = 1;
    while i < args.len() {
        if args[i] == "--json" && i + 1 == args.len() {
            i += 1;
            continue;
        }
        if i + 1 >= args.len() {
            return Err(bad());
        }
        let key = match (verb.as_str(), args[i].as_str()) {
            ("list", "--session") => "session",
            ("list", "--query") => "query",
            ("list", "--offset") => "offset",
            ("list", "--limit") => "limit",
            ("query", "--id") => "pane",
            _ => return Err(bad()),
        };
        if params.get(key).is_some() {
            return Err(bad());
        }
        params[key] = if matches!(key, "offset" | "limit") {
            json!(args[i + 1].parse::<u64>().map_err(|_| bad())?)
        } else {
            json!(args[i + 1])
        };
        i += 2;
    }
    if verb == "query" && params.get("pane").is_none() {
        return Err(bad());
    }
    if !matches!(verb.as_str(), "list" | "query") {
        return Err(bad());
    }
    Ok(request(&format!("job.{verb}"), params))
}

/// Every running engine (in lookup order) whose sessions include this exact
/// name or ID, with its package version. Read-only; unreachable engines are
/// skipped. An engine holding the name twice is still one match: attaching
/// there reports that ambiguity itself.
fn engines_with_session(
    order: &[std::path::PathBuf],
    name: &str,
) -> Vec<(std::path::PathBuf, String)> {
    order
        .iter()
        .filter(|socket| startup::connect(socket).is_ok())
        .filter_map(|socket| {
            let list = rpc_quiet(socket, &request("session.list", json!({}))).ok()?;
            if matches!(named_session_id(&list, name), Ok(None)) {
                return None;
            }
            let version = rpc_quiet(socket, &request("version", json!({})))
                .ok()
                .and_then(|v| engine::display_version(&v["result"]))
                .unwrap_or_else(|| "unknown".into());
            Some((socket.clone(), version))
        })
        .collect()
}
// Exact identities take precedence; duplicate names never select an arbitrary session.
/// The engine that already holds this exact session name or ID. A name held
/// by sessions in several engines is refused: attach by session ID instead.
fn find_session(
    order: &[std::path::PathBuf],
    name: Option<&str>,
) -> Result<Option<std::path::PathBuf>, String> {
    let Some(name) = name else { return Ok(None) };
    let found = engines_with_session(order, name);
    match found.as_slice() {
        [] => Ok(None),
        [(socket, _)] => Ok(Some(socket.clone())),
        _ => {
            let mut message = format!(
                "Session name \"{name}\" exists in {} engines; choose one by ID:",
                found.len()
            );
            for (socket, version) in &found {
                let ids = rpc_quiet(socket, &request("session.list", json!({})))
                    .ok()
                    .and_then(|v| v["result"].as_array().cloned())
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|row| row["name"] == name)
                    .filter_map(|row| row["id"].as_str().map(str::to_owned))
                    .collect::<Vec<_>>();
                for id in ids {
                    message.push_str(&format!("\n  ruwac -r {id}    (engine {version})"));
                }
            }
            Err(message)
        }
    }
}
/// Status-bar note naming the engine an attachment lives in.
fn engine_note(socket: &std::path::Path, others: &[(std::path::PathBuf, String)]) -> String {
    let version = rpc_quiet(socket, &request("version", json!({})))
        .ok()
        .and_then(|v| engine::display_version(&v["result"]))
        .unwrap_or_else(|| "unknown".into());
    let elsewhere: Vec<_> = others
        .iter()
        .filter(|(s, _)| s != socket)
        .map(|(_, v)| v.as_str())
        .collect();
    if elsewhere.is_empty() {
        format!(" · engine {version}")
    } else {
        format!(
            " · engine {version} · NAME ALSO IN {}",
            elsewhere.join(", ")
        )
    }
}
fn rpc_quiet(socket: &std::path::Path, r: &Request) -> io::Result<Value> {
    let mut s = startup::connect(socket)?;
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    s.set_write_timeout(Some(Duration::from_secs(5)))?;
    write_frame(&mut s, r)?;
    let v = read_frame(&mut s)?;
    if v["version"] != 0 || v["id"] != r.id || v.get("error").is_some() {
        return Err(io::Error::other("request failed"));
    }
    Ok(v)
}
fn named_session_id(reply: &Value, name: &str) -> io::Result<Option<String>> {
    let sessions = reply["result"]
        .as_array()
        .ok_or_else(|| io::Error::other("invalid session list response"))?;
    if ruwac_protocol::valid_id(name, "session") {
        return Ok(sessions
            .iter()
            .find(|s| s["id"] == name)
            .map(|_| name.to_owned()));
    }
    let matches: Vec<_> = sessions.iter().filter(|s| s["name"] == name).collect();
    match matches.as_slice() {
        [] => Ok(None),
        [session] => session["id"]
            .as_str()
            .map(|id| Some(id.to_owned()))
            .ok_or_else(|| io::Error::other("session has no ID")),
        _ => Err(io::Error::other(
            "multiple sessions have this name; use ruwac -ls, then ruwac -r SESSION_ID",
        )),
    }
}

fn gui_entry() -> io::Result<PathBuf> {
    let binary = std::env::current_exe()?;
    let installed = binary
        .parent()
        .unwrap_or(std::path::Path::new("."))
        .join("ruwac-desktop");
    let entry = std::env::var_os("RUWAC_GUI_ENTRY")
        .map(PathBuf::from)
        .unwrap_or(installed);
    if !entry.is_file() {
        return Err(io::Error::other(
            "GUI unavailable: optional compiled ruwac-desktop is not installed",
        ));
    }
    Ok(entry)
}

fn helper_command(program: &str, package_tool: bool) -> std::process::Command {
    let mut command = std::process::Command::new(program);
    if package_tool {
        // The system updater receives no caller-selected search path or configuration.
        command
            .env_clear()
            .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin");
    }
    command
}

fn print_distribution_update_help() {
    println!(
        "Usage:\n  ruwac update check [--json]\n  ruwac update status [--json]\n  ruwac update apply [--graphical]\n\n{}",
        ruwac_protocol::DISTRIBUTION_UPDATE_HINT
    );
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    use ruwac_pty::image_offer::provider;

    let mut args = std::env::args();
    let program = args.next().unwrap_or_default();
    let mut a: Vec<_> = args.collect();
    if std::path::Path::new(&program)
        .file_name()
        .is_some_and(|name| name == "wl-paste")
    {
        if std::env::var_os(provider::ENABLED_ENV).as_deref() != Some(std::ffi::OsStr::new("1")) {
            return Err("Private Kimi clipboard helper requires a managed headless launch".into());
        }
        let bytes = provider::read(&a)?.ok_or("No pending PNG clipboard offer")?;
        std::io::Write::write_all(&mut io::stdout().lock(), &bytes)?;
        return Ok(());
    }
    if a.as_slice() == ["--internal-kimi-clipboard-path"] {
        let directory = provider::helper_directory()?;
        let path = directory
            .to_str()
            .filter(|path| !path.contains([':', '\r', '\n']))
            .ok_or("Private clipboard helper path cannot be exported")?;
        println!("{path}");
        return Ok(());
    }
    if a.first().is_some_and(|command| command == "codex-voice") {
        return Err("The PipeWire voice adapter is available in Fedora RUWAC.".into());
    }
    #[cfg(target_os = "macos")]
    if a == ["-v"] || a == ["-V"] {
        println!("{}", engine::installed_port_version());
        return Ok(());
    }
    flags::normalize(&mut a);
    let mut socket = PathBuf::from(std::env::var("RUWAC_SOCKET").unwrap_or_else(|_| {
        format!(
            "{}/control.sock",
            std::env::var("XDG_RUNTIME_DIR")
                .map(|r| format!("{r}/ruwac"))
                .unwrap_or_else(|_| format!("/tmp/ruwac-{}", unsafe { libc::geteuid() }))
        )
    }));
    let mut host = None;
    let mut remote_binary = None;
    let mut explicit_socket = None;
    while a
        .first()
        .is_some_and(|v| matches!(v.as_str(), "--socket" | "--host" | "--remote-binary"))
    {
        if a.len() < 3 {
            return Err("global option requires a value and command".into());
        }
        let option = a.remove(0);
        let value = a.remove(0);
        match option.as_str() {
            "--socket" => {
                if explicit_socket.replace(PathBuf::from(&value)).is_some() {
                    return Err("duplicate --socket".into());
                }
                socket = PathBuf::from(value);
            }
            "--host" => {
                if host.replace(value).is_some() {
                    return Err("duplicate --host".into());
                }
            }
            "--remote-binary" => {
                if remote_binary.replace(value).is_some() {
                    return Err("duplicate --remote-binary".into());
                }
            }
            _ => unreachable!(),
        }
    }
    if remote_binary.is_some() && host.is_none() {
        return Err("--remote-binary requires --host".into());
    }
    if let Some(first) = a.first_mut() {
        if let Some(canonical) = alias(first) {
            *first = canonical.into();
        }
    }
    let is_update = a.first().is_some_and(|command| command == "update");
    let distribution = is_update
        && host.is_none()
        && std::env::current_exe().is_ok_and(|exe| ruwac_protocol::distribution_installation(&exe));
    if distribution && matches!(a.get(1).map(String::as_str), Some("-c" | "--check")) {
        a[1] = "check".into();
    }
    if is_update && a.get(1).is_some_and(|v| v == "check") {
        if a.len() > 3 || (a.len() == 3 && a[2] != "--json") || explicit_socket.is_some() {
            return Err("usage: ruwac [--host HOST] update check [--json]".into());
        }
        let report = if let Some(host) = host {
            let remote = remote::Remote {
                host,
                binary: remote_binary.unwrap_or_else(|| "ruwac".into()),
                socket: None,
            };
            remote.validate()?;
            remote.update_check()?["result"].clone()
        } else {
            if !engine::package_update_supported() {
                return Err(ruwac_protocol::DISTRIBUTION_UPDATE_HINT.into());
            }
            let output = helper_command(engine::PACKAGE_UPDATE, true)
                .arg("--check")
                .output()?;
            engine::update_check_result(output)?
        };
        let message = engine::check_human(&report)?;
        if a.len() == 3 {
            println!("{}", json!({"version":0,"result":report}));
        } else {
            println!("{message}");
        }
        return Ok(());
    }
    if is_update && a.get(1).is_some_and(|v| v == "status") {
        if a.len() > 3 || (a.len() == 3 && a[2] != "--json") {
            return Err("usage: ruwac update status [--json]".into());
        }
        let report = if let Some(host) = host {
            let remote = remote::Remote {
                host,
                binary: remote_binary.unwrap_or_else(|| "ruwac".into()),
                socket: explicit_socket,
            };
            remote.validate()?;
            remote.update_status()?["result"].clone()
        } else {
            engine::update_status(&socket)
        };
        if a.len() == 3 {
            println!("{}", json!({"version":0,"result":report}));
        } else {
            println!("{}", engine::update_human(&report));
        }
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    if is_update && host.is_none() {
        return Err("Update RUWAC for macOS using its Homebrew cask.".into());
    }
    if is_update {
        let apply = a.get(1).is_some_and(|arg| arg == "apply");
        let graphical = apply && a.get(2).is_some_and(|arg| arg == "--graphical");
        if apply && a.len() != 2 + usize::from(graphical) {
            return Err("usage: ruwac update apply [--graphical]".into());
        }
        if explicit_socket.is_some() {
            return Err("package updates address a machine, without --socket".into());
        }
        if let Some(host) = host {
            if !apply || graphical {
                return Err("remote package update: ruwac --host HOST update apply".into());
            }
            let remote = remote::Remote {
                host,
                binary: remote_binary.unwrap_or_else(|| "ruwac".into()),
                socket: None,
            };
            remote.validate()?;
            remote.update_apply()?;
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        if distribution && matches!(a.get(1).map(String::as_str), Some("-h" | "--help")) {
            print_distribution_update_help();
            return Ok(());
        }
        return Err(ruwac_protocol::DISTRIBUTION_UPDATE_HINT.into());
    }
    // The implicit per-user default routes between engines (engine.rs). An
    // explicit --socket, RUWAC_SOCKET (set inside every pane) or --host stays literal.
    let implicit =
        explicit_socket.is_none() && std::env::var_os("RUWAC_SOCKET").is_none() && host.is_none();
    // Inside a pane RUWAC_SOCKET names that pane's engine. It stays the place
    // for new work, but existing sessions are found by name in every engine
    // of the same per-user directory (a pane of an older engine must not
    // create a second "d" beside the one that already runs elsewhere).
    let per_user_default = PathBuf::from(format!(
        "{}/control.sock",
        std::env::var("XDG_RUNTIME_DIR")
            .map(|r| format!("{r}/ruwac"))
            .unwrap_or_else(|_| format!("/tmp/ruwac-{}", unsafe { libc::geteuid() }))
    ));
    let pane_routed = !implicit
        && explicit_socket.is_none()
        && host.is_none()
        && socket.parent().is_some()
        && socket.parent() == per_user_default.parent();
    let has_explicit_socket = explicit_socket.is_some();
    let remote = host.map(|host| remote::Remote {
        host,
        binary: remote_binary.unwrap_or_else(|| "ruwac".into()),
        socket: explicit_socket,
    });
    if let Some(remote) = &remote {
        remote.validate()?;
        match a.first().map(String::as_str) {
            Some("engine") => {
                let args: Vec<_> = a[1..].iter().map(String::as_str).collect();
                if args == ["restart"] {
                    remote.engine_restart()?;
                    return Ok(());
                }
                if matches!(args.as_slice(), ["activate"] | ["activate", "--json"]) {
                    if remote.socket.is_some() {
                        return Err("engine activate selects the remote user's default route; omit --socket".into());
                    }
                    println!("{}", remote.engine_activate()?);
                    return Ok(());
                }
                if !matches!(
                    args.as_slice(),
                    ["show"] | ["status"] | ["status", "--json"]
                ) {
                    return Err("Remote engine commands: --host HOST engine show|status|activate [--json], or --host HOST --socket PATH engine restart.".into());
                }
                let report = remote.engine_status()?;
                if a[1] == "show" {
                    if !report["result"]["machine"].is_object() {
                        return Err(
                            "Update the remote CLI to show its complete engine inventory".into(),
                        );
                    }
                    println!("{}", engine::human(&report["result"]["machine"]));
                } else {
                    println!("{report}");
                }
                return Ok(());
            }
            Some("doctor") => {
                doctor::options(&a[1..])?;
                if a[1..].iter().any(|s| s == "--repair") {
                    return Err("remote terminal repair requires running doctor directly in its foreground TTY".into());
                }
                let v = remote.doctor(&a[1..])?;
                println!("{v}");
                if v["result"]["ok"] != true {
                    return Err("remote diagnostics failed".into());
                }
                return Ok(());
            }
            Some("start") => {
                if a.len() != 1 {
                    return Err("start takes no command options".into());
                }
                println!("{}", remote.start()?);
                return Ok(());
            }
            Some("attach") => {
                let (session, window, viewer) = attach_options(&a[1..])?;
                remote.attach_with_options(session, window, viewer)?;
                return Ok(());
            }
            Some("workspace" | "rdp" | "host") => {
                let req = workspace_api::parse(&a[0], &a[1..])?;
                let v = remote.gui(&req)?;
                println!("{v}");
                if v.get("error").is_some() {
                    return Err("remote GUI operation failed".into());
                }
                return Ok(());
            }
            Some("image-attach") => {
                if a.len() != 4 {
                    return Err(
                        "--host HOST image-attach pane_ID LOCAL_PNG REMOTE_PRIVATE_DIRECTORY"
                            .into(),
                    );
                }
                println!(
                    "{}",
                    image_transfer::send(
                        &remote.host,
                        &|q| remote.rpc(q),
                        &|input| remote.image_transfer(input),
                        &a[1],
                        &a[2],
                        &a[3]
                    )?
                );
                return Ok(());
            }
            Some("gui" | "serve" | "image-stage" | "image-receive" | "image-offer" | "gui-request") => return Err(
                "--host supports authenticated control; launch the GUI directly on its endpoint"
                    .into(),
            ),
            _ => (),
        }
    }
    #[cfg(target_os = "macos")]
    if remote.is_none() {
        if let Some(desktop) = mac_desktop::Desktop::installed() {
            let requested = (!implicit).then_some(socket.as_path());
            if a.first().is_some_and(|command| command == "gui") {
                return desktop.gui(requested, has_explicit_socket, &a[1..]).map_err(Into::into);
            }
            if a == ["engine", "gui"] {
                return desktop.engine_gui(requested).map_err(Into::into);
            }
            if implicit && a.first().is_some_and(|command| matches!(command.as_str(), "-ls" | "-list")) {
                socket = mac_desktop::Desktop::default_socket();
                if a == ["-ls", "--json"] || a == ["-list", "--json"] {
                    a.push("--all-engines".into());
                }
            }
        }
    }
    let mut listing_engines = Vec::new();
    let mut session_engines = Vec::new();
    // -wipe without --socket/--host cleans every engine of this user, like -ls lists them.
    let mut wipe_engines: Vec<std::path::PathBuf> = Vec::new();
    if pane_routed {
        let named = a.get(1).filter(|_| a.len() == 2).map(String::as_str);
        let mut order = vec![socket.clone()];
        order.extend(
            engine::lookup_order(&per_user_default)
                .into_iter()
                .filter(|s| *s != socket),
        );
        match a.first().map(String::as_str) {
            Some("-S" | "-R" | "-dmS" | "-r" | "-x") if named.is_some() => {
                if let Some(found) = find_session(&order, named)? {
                    socket = found;
                }
                session_engines = engines_with_session(&order, named.unwrap_or_default());
            }
            Some("-ls" | "-list") => listing_engines = order,
            Some("-wipe" | "wipe") => wipe_engines = order,
            _ => (),
        }
    }
    if implicit {
        let default = socket.clone();
        let named = a.get(1).filter(|_| a.len() >= 2).map(String::as_str);
        let order = engine::lookup_order(&default);
        match a.first().map(String::as_str) {
            // Existing named sessions are attached where they live; only a
            // genuinely new session goes to the installed engine.
            Some("-S" | "-R" | "-dmS") if a.len() == 2 => {
                socket = match find_session(&order, named)? {
                    Some(found) => found,
                    None => engine::route_for_new_work(&default)?,
                };
                session_engines = engines_with_session(&order, named.unwrap_or_default());
            }
            Some("-S" | "-r" | "-x" | "-R") => {
                socket =
                    find_session(&order, named)?.unwrap_or_else(|| engine::current_route(&default));
                if let Some(named) = named {
                    session_engines = engines_with_session(&order, named);
                }
            }
            Some("start" | "gui") => socket = engine::route_for_new_work(&default)?,
            Some("session") if a.get(1).map(String::as_str) == Some("create") => {
                socket = engine::route_for_new_work(&default)?
            }
            Some("-ls" | "-list") => listing_engines = engine::lookup_order(&default),
            Some("-wipe" | "wipe") => wipe_engines = order,
            Some("engine" | "serve") | None => (),
            _ => socket = engine::current_route(&default),
        }
    }
    let call = |request: &Request| match &remote {
        Some(remote) => remote.rpc(request),
        None => rpc(&socket, request),
    };
    // Resolve defaults where the new shell will run. Raw RPC/request remains literal.
    // Supplying argv also fixes shell startup against an already-running older daemon.
    let spawn_call = |request: &Request| {
        let mut request = request.clone();
        if request.method == "session.create"
            && request.params["size_policy"] == "controller_owned"
            && call(&ruwac_protocol::request("capabilities", json!({})))?["result"]["controller_owned_sizing"]
                != 1
        {
            return Err(io::Error::other(
                "This daemon does not support controller-owned sizing; no legacy fallback was created",
            ));
        }
        if matches!(
            request.method.as_str(),
            "session.create" | "window.create" | "pane.create"
        ) && request.params.get("argv").is_none()
        {
            request.params["argv"] = json!(match &remote {
                Some(remote) => ruwac_pty::shell::terminal_argv(remote.shell_argv()?),
                None => ruwac_pty::shell::default_terminal_argv().map_err(io::Error::other)?,
            });
        }
        call(&request)
    };
    if let Some(reply) = multiplexer::run(&a, call, spawn_call)? {
        println!("{reply}");
        return Ok(());
    }
    if a.len() >= 4 && a[0] == "-S" && a[2] == "-X" {
        let sessions = call(&request("session.list", json!({})))?;
        let id = named_session_id(&sessions, &a[1])?.ok_or("No exact named session")?;
        let session = sessions["result"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == id)
            .unwrap();
        let window = session["active_window"].clone();
        let name = ruwac_protocol::screen_command(&a[3]);
        let args = &a[4..];
        let pane = || -> io::Result<Value> {
            let windows = call(&request("window.list", json!({"session":id})))?;
            windows["result"]
                .as_array()
                .and_then(|rows| rows.iter().find(|r| r["id"] == window))
                .map(|row| row["active_pane"].clone())
                .filter(|id| {
                    id.as_str()
                        .is_some_and(|s| ruwac_protocol::valid_id(s, "pane"))
                })
                .ok_or_else(|| io::Error::other("Active window or pane changed; retry"))
        };
        let reply = match (name, args) {
            ("stuff", [text]) => {
                ruwac_protocol::checked_text(text).map_err(|e| io::Error::other(e.message))?;
                call(&request("pane.sendText", json!({"pane":pane()?,"text":text})))?
            }
            ("paste", []) => call(&request("buffer.paste", json!({"pane":pane()?})))?,
            ("split", []) => spawn_call(&request("pane.create", json!({"window":window,"orientation":"horizontal"})))?,
            ("split", [flag]) if flag=="-v" => spawn_call(&request("pane.create", json!({"window":window,"orientation":"vertical"})))?,
            ("info", []) => {
                let rows=call(&request("pane.list",json!({"session":id})))?;
                json!({"result":{"session":id,"window":window,"active_pane":pane()?,"panes":rows["result"].as_array().ok_or("Pane list unavailable")?.iter().filter(|p|p["window"]==window).collect::<Vec<_>>()}})
            }
            ("new", [] | [_]) => spawn_call(&request("window.create", json!({"session":id,"name":args.first().map(String::as_str).unwrap_or("shell")})))?,
            ("rename", [_, ..]) => call(&request("window.rename", json!({"window":window,"name":args.join(" ")})))?,
            ("windows", []) => call(&request("window.list", json!({"session":id})))?,
            ("next" | "prev", []) => call(&request("window.cycle", json!({"session":id,"previous":name=="prev"})))?,
            ("other", []) => call(&request("window.previous", json!({"session":id})))?,
            ("select", [index]) => {
                let windows = call(&request("window.list", json!({"session":id})))?;
                let row = windows["result"].as_array().and_then(|rows| index.parse::<usize>().ok().and_then(|i| rows.get(i))).ok_or("select requires an available window index")?;
                call(&request("window.select", json!({"window":row["id"]})))?
            }
            ("kill" | "quit", []) => {
                let panes = call(&request("pane.list", json!({"session":id})))?;
                for pane in panes["result"].as_array().ok_or("Pane list unavailable")?.iter().filter(|p| name == "quit" || p["window"] == window) {
                    call(&request("pane.close", json!({"pane":pane["id"]})))?;
                }
                json!({"result":{"closed":true}})
            }
            _ => return Err("Supported -S NAME -X commands: screen [NAME], title NAME, windows, next, prev, other, select N, stuff TEXT, paste, split [-v], info, kill, quit".into()),
        };
        println!("{reply}");
        return Ok(());
    }
    if a.len() == 3 && matches!(a[0].as_str(), "-r" | "-x") && a[1] == "--session" {
        a.remove(1);
    }
    match a.first().map(String::as_str) {
        Some("engine") => {
            use std::os::unix::process::CommandExt;
            let args: Vec<_> = a[1..].iter().map(String::as_str).collect();
            let result = match args.as_slice() {
                ["activate"] | ["activate", "--json"] => {
                    if has_explicit_socket || std::env::var_os("RUWAC_STATE_FILE").is_some() {
                        return Err("engine activate selects the per-user default; omit --socket and unset RUWAC_STATE_FILE".into());
                    }
                    let active = engine::route_for_new_work(&per_user_default)?;
                    let started = startup::ensure(&active)?;
                    let mut report = engine::status(&active)?;
                    report["start_requested"] = json!(started);
                    report["machine"] = engine::inventory(&per_user_default)?;
                    report
                }
                ["status"] | ["status", "--json"] => {
                    // Original single-engine fields stay top-level for existing tooling.
                    let mut report = engine::status(&socket)?;
                    report["machine"] = engine::inventory(&socket)?;
                    report
                }
                ["show"] => {
                    println!("{}", engine::human(&engine::inventory(&socket)?));
                    return Ok(());
                }
                ["stop"] | ["stop", "--json"] => engine::stop(&socket, None)?,
                ["stop", "--legacy-confirm", pid] => engine::stop(
                    &socket,
                    Some(pid.parse().map_err(|_| "--legacy-confirm takes the engine PID")?),
                )?,
                ["restart"] if has_explicit_socket => {
                    restart::interactive(&socket)?;
                    return Ok(());
                }
                ["restart", "--desktop-pipe"] if has_explicit_socket => {
                    restart::desktop_pipe(&socket)?;
                    return Ok(());
                }
                ["restart"] => return Err("Choose the engine socket from engine show, then run ruwac --socket PATH engine restart.".into()),
                ["new"] | ["new", "--json"] => engine::start_separate(&socket)?,
                ["route", "--history", history, "--json"] => {
                    engine::route_for_desktop(&socket, std::path::Path::new(history))?
                }
                #[cfg(target_os = "macos")]
                ["prepare-workspace", "--history", history, "--json"] if remote.is_none() => {
                    engine::prepare_desktop_workspace(&socket, std::path::Path::new(history))?
                }
                ["sessions", "--history", history, "--json"] if remote.is_none() => {
                    engine::desktop_session_catalog(&socket, std::path::Path::new(history))?
                }
                ["reopen", "--history", history, "--session", session, "--json"] if remote.is_none() => {
                    engine::reopen_saved_session(&socket, std::path::Path::new(history), session)?
                }
                ["gui"] => {
                    let entry = gui_entry()?;
                    let separate = engine::start_separate(&socket)?;
                    let socket = separate["engine"]["socket"]
                        .as_str()
                        .ok_or("engine socket missing")?;
                    let history = separate["history"]
                        .as_str()
                        .ok_or("engine history missing")?;
                    return Err(std::process::Command::new(entry)
                        .args([
                            "--socket",
                            socket,
                            "--new-instance",
                            "--window-id",
                            &ruwac_protocol::id("window"),
                        ])
                        .env("RUWAC_STATE_FILE", history)
                        .env("RUWAC_SOCKET", socket)
                        .exec()
                        .into());
                }
                _ => return Err("usage: ruwac engine show | engine status|activate|new|stop [--json] | engine route --history FILE --json | engine gui | engine stop --legacy-confirm PID | --socket PATH engine restart".into()),
            };
            println!("{}", json!({"version":0,"result":result}));
        }
        Some("-wipe" | "wipe") => {
            let args: Vec<_> = a[1..].iter().filter(|v| v.as_str() != "--json").collect();
            if args.len() > 1 || a.len() > 3 {
                return Err("usage: ruwac -wipe [NAME_OR_SESSION_ID] [--json]".into());
            }
            let mut targets = vec![socket.clone()];
            if !wipe_engines.is_empty() {
                targets = match args.first() {
                    // A named session is cleaned where it lives; ambiguity is refused.
                    Some(name) => vec![
                        find_session(&wipe_engines, Some(name.as_str()))?
                            .ok_or("No session with this exact name or ID")?,
                    ],
                    None => wipe_engines
                        .iter()
                        .filter(|s| startup::connect(s).is_ok())
                        .cloned()
                        .collect(),
                };
            }
            let mut result = json!({"removed_panes":0,"removed_windows":0,"removed_sessions":0,"live_processes_preserved":true,"engines":[]});
            for target in &targets {
                let one = |m: &str, p: Value| -> io::Result<Value> {
                    if remote.is_some() {
                        call(&request(m, p)).map(|v| v["result"].clone())
                    } else {
                        rpc(target, &request(m, p)).map(|v| v["result"].clone())
                    }
                };
                let selected = args
                    .first()
                    .map(|name| {
                        named_session_id(&json!({"result":one("session.list", json!({}))?}), name)?
                            .ok_or_else(|| {
                                io::Error::other("No session with this exact name or ID")
                            })
                    })
                    .transpose()?;
                let part = cleanup::wipe(selected.as_deref(), one)?;
                for key in ["removed_panes", "removed_windows", "removed_sessions"] {
                    result[key] =
                        json!(result[key].as_u64().unwrap_or(0) + part[key].as_u64().unwrap_or(0));
                }
                result["engines"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"socket":target,"result":part}));
            }
            if a.iter().any(|v| v == "--json") {
                println!("{result}");
            } else {
                println!(
                    "Removed {} dead sessions and {} dead windows; live processes preserved.",
                    result["removed_sessions"], result["removed_windows"]
                );
            }
        }
        Some("kill-session") => {
            if a.len() != 2 {
                return Err(
                    "usage: ruwac kill-session NAME_OR_SESSION_ID (closes its programs)".into(),
                );
            }
            let id = named_session_id(&call(&request("session.list", json!({})))?, &a[1])?
                .ok_or("No session with this exact name or ID")?;
            let panes = call(&request("pane.list", json!({"session":id})))?;
            for pane in panes["result"].as_array().ok_or("Pane list unavailable")? {
                call(&request("pane.close", json!({"pane":pane["id"]})))?;
            }
            if named_session_id(&call(&request("session.list", json!({})))?, &id)?.is_some() {
                return Err("Session changed while closing; inspect ruwac -ls and retry".into());
            }
            println!("Closed session {id}");
        }
        Some("-ls" | "-list") => {
            let all_engines = a.len() == 3 && a[1] == "--json" && a[2] == "--all-engines";
            if !all_engines && (a.len() > 2 || (a.len() == 2 && a[1] != "--json")) {
                return Err("usage: ruwac -ls [--json [--all-engines]]".into());
            }
            if all_engines {
                if remote.is_some() {
                    return Err("--all-engines lists only this computer's engines".into());
                }
                listing_engines = engine::lookup_order(&socket);
            }
            if all_engines || listing_engines.len() > 1 {
                // Sessions of every running engine, each labelled with its engine.
                let mut sections = Vec::new();
                let mut all = Vec::new();
                let mut running = 0usize;
                for engine_socket in &listing_engines {
                    let Some(version) = rpc_quiet(engine_socket, &request("version", json!({})))
                        .ok()
                        .and_then(|v| engine::display_version(&v["result"]))
                    else {
                        continue;
                    };
                    running += 1;
                    let mut reply = rpc_quiet(engine_socket, &request("session.list", json!({})))?;
                    if let Some(rows) = reply["result"].as_array_mut() {
                        for row in rows.iter_mut() {
                            let panes = rpc_quiet(
                                engine_socket,
                                &request("pane.list", json!({"session":row["id"]})),
                            )?;
                            row["ended"] = json!(panes["result"].as_array().is_some_and(|ps| {
                                ps.iter()
                                    .all(|p| p["ended"] == true || p["restored"] == true)
                            }));
                            row["engine"] = json!(version);
                            row["engine_socket"] = json!(engine_socket);
                            all.push(row.clone());
                        }
                    }
                    if reply["result"].as_array().is_some_and(|r| !r.is_empty()) {
                        sections.push((version, engine_socket.clone(), reply));
                    }
                }
                // The same name in several engines: -S/-r NAME refuses it.
                let mut engines_by_name: std::collections::BTreeMap<String, Vec<String>> =
                    Default::default();
                for row in &all {
                    if let (Some(name), Some(version)) =
                        (row["name"].as_str(), row["engine"].as_str())
                    {
                        engines_by_name
                            .entry(name.into())
                            .or_default()
                            .push(version.into());
                    }
                }
                // Several sessions of one name in a single engine are also ambiguous;
                // list each engine once.
                engines_by_name.retain(|_, v| v.len() > 1);
                for versions in engines_by_name.values_mut() {
                    versions.dedup();
                }
                for row in all.iter_mut() {
                    row["duplicate_name"] = json!(
                        row["name"]
                            .as_str()
                            .is_some_and(|n| engines_by_name.contains_key(n))
                    );
                }
                if a.len() == 2 || all_engines {
                    println!("{}", json!({"version":0,"result":all}));
                } else if sections.len() <= 1 && running <= 1 {
                    let reply = sections.pop().map(|s| s.2).unwrap_or(json!({"result":[]}));
                    println!("{}", session_listing(&reply)?);
                } else {
                    let route = engine::current_route(&per_user_default);
                    if sections.is_empty() {
                        println!(
                            "No RUWAC sessions in {running} running engines. Create one with: ruwac -S NAME"
                        );
                    }
                    for (version, engine_socket, reply) in sections {
                        let role = if engine_socket == route {
                            "new sessions"
                        } else {
                            "preserved"
                        };
                        println!("Engine {version} ({role}) · {}", engine_socket.display());
                        println!("{}\n", session_listing(&reply)?);
                    }
                    for (name, versions) in &engines_by_name {
                        println!(
                            "! Session name \"{name}\" is used {} times (engine {}); ruwac -r NAME refuses it, attach with ruwac -r SESSION_ID",
                            all.iter().filter(|r| r["name"] == name.as_str()).count(),
                            versions.join(", ")
                        );
                    }
                }
                return Ok(());
            }
            let mut reply = call(&request("session.list", json!({})))?;
            if a.len() == 2 {
                println!("{reply}");
            } else {
                if let Some(rows) = reply["result"].as_array_mut() {
                    for row in rows {
                        let panes = call(&request("pane.list", json!({"session":row["id"]})))?;
                        row["ended"] = json!(panes["result"].as_array().is_some_and(|ps| {
                            ps.iter()
                                .all(|p| p["ended"] == true || p["restored"] == true)
                        }));
                    }
                }
                println!("{}", session_listing(&reply)?);
            }
        }
        Some("-S" | "-r" | "-x" | "-R" | "-dmS") => {
            if a.len() != 2 || a[1].trim().is_empty() || a[1].chars().any(char::is_control) {
                return Err(
                    "usage: ruwac -S NAME (create/attach) or ruwac -r NAME_OR_SESSION_ID (reattach only)".into(),
                );
            }
            if !matches!(a[0].as_str(), "-dmS")
                && (!io::stdin().is_terminal() || !io::stdout().is_terminal())
            {
                return Err("-S/-r requires an interactive terminal; use session create --name NAME --detach --json for automation".into());
            }
            if matches!(a[0].as_str(), "-S" | "-R" | "-dmS") {
                match &remote {
                    Some(remote) => {
                        remote.start()?;
                    }
                    None => {
                        startup::ensure(&socket)?;
                    }
                }
            }
            let mut id = match named_session_id(&call(&request("session.list", json!({})))?, &a[1])? {
                Some(id) => id,
                None if matches!(a[0].as_str(), "-r" | "-x") || ruwac_protocol::valid_id(&a[1], "session") => {
                    return Err("No session with this exact name or ID; use -S NAME to create a named session".into());
                }
                None => {
                    spawn_call(&request("session.create", json!({"name": a[1]})))?["result"]["session"]
                        .as_str()
                        .ok_or("session creation returned no ID")?
                        .to_owned()
                }
            };
            let panes = call(&request("pane.list", json!({"session":id})))?;
            let dead = panes["result"].as_array().is_some_and(|rows| {
                !rows.is_empty()
                    && rows
                        .iter()
                        .all(|p| p["ended"] == true || p["restored"] == true)
            });
            if dead {
                if matches!(a[0].as_str(), "-r" | "-x") {
                    return Err("This session has ended. Use -S NAME to start a new one, or -wipe to remove dead sessions. Explicit history remains available through attach --session ID.".into());
                }
                let listed = call(&request("session.list", json!({})))?;
                let name = listed["result"]
                    .as_array()
                    .and_then(|rows| rows.iter().find(|row| row["id"] == id))
                    .and_then(|row| row["name"].as_str())
                    .ok_or("Session changed; retry")?
                    .to_owned();
                cleanup::wipe(Some(&id), |m, p| {
                    call(&request(m, p)).map(|v| v["result"].clone())
                })?;
                id = spawn_call(&request("session.create", json!({"name":name})))?["result"]["session"].as_str().ok_or("Session creation returned no ID")?.to_owned();
            }
            if matches!(a[0].as_str(), "-dmS") {
                println!("Detached session {} ({id})", a[1]);
                return Ok(());
            }
            match &remote {
                Some(remote) => remote.attach(&id)?,
                None => {
                    ruwac_tui::set_engine_note(engine_note(&socket, &session_engines));
                    ruwac_tui::attach(&socket, &id)?
                }
            }
        }
        Some("doctor") => {
            let v = doctor::run(&socket, &a[1..])?;
            println!("{v}");
            if v["result"]["ok"] != true {
                return Err("requested diagnostics failed".into());
            }
        }
        Some("--version") => println!("RUWAC {}", env!("CARGO_PKG_VERSION")),
        Some("--port-version") => println!("{}", engine::installed_port_version()),
        Some("session" | "window" | "pane" | "buffer") => {
            println!("{}", spawn_call(&named_request(&a)?)?)
        }
        Some("shell-argv") => {
            if remote.is_some() || a.len() != 1 {
                return Err("shell-argv is endpoint-local and takes no options".into());
            }
            println!(
                "{}",
                json!({"version":0,"result":{"argv":ruwac_pty::shell::default_argv().map_err(io::Error::other)?}})
            );
        }
        Some("job") => println!("{}", call(&job_request(&a[1..])?)?),
        Some("gui") => {
            use std::os::unix::process::CommandExt;
            let entry = gui_entry()?;
            if !a[1..]
                .iter()
                .any(|s| matches!(s.as_str(), "--help" | "--version"))
            {
                startup::ensure(&socket)?;
            }
            return Err(std::process::Command::new(entry)
                .arg("--socket")
                .arg(&socket)
                .args(&a[1..])
                .exec()
                .into());
        }
        Some("start") => {
            if a.len() != 1 {
                return Err("start takes only --socket before command".into());
            }
            let started = startup::ensure(&socket)?;
            println!(
                "{}",
                json!({"version":0,"result":{"ready":true,"start_requested":started}})
            );
        }
        Some("workspace" | "rdp" | "host") => {
            let req = workspace_api::parse(&a[0], &a[1..])?;
            let v = workspace_api::exchange(&socket, &req)?;
            println!("{v}");
            if v.get("error").is_some() {
                return Err("GUI operation failed".into());
            }
        }
        Some("gui-request") => {
            if a.len() != 1 {
                return Err("gui-request takes one JSON stdin request and no options".into());
            }
            let mut bytes = Vec::new();
            io::stdin()
                .take(ruwac_protocol::MAX_FRAME as u64 + 1)
                .read_to_end(&mut bytes)?;
            if bytes.len() > ruwac_protocol::MAX_FRAME {
                return Err("GUI request exceeds frame cap".into());
            }
            let req: Request = serde_json::from_slice(&bytes)?;
            let v = workspace_api::exchange(&socket, &req)?;
            println!("{v}");
            if v.get("error").is_some() {
                return Err("GUI operation failed".into());
            }
        }
        Some("serve") => {
            let required_session = match a.as_slice() {
                [_] => None,
                [_, flag, session] if flag == "--restore-session"
                    && ruwac_protocol::valid_id(session, "session")
                    && std::env::var_os("RUWAC_STATE_FILE").is_some() => Some(session.as_str()),
                _ => return Err("serve requires an explicit checkpoint for --restore-session".into()),
            };
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()?
                .block_on(ruwac_daemon::serve(&socket, required_session))?;
        }
        Some("attach") => {
            let (session, window, viewer) = attach_options(&a[1..])?;
            drop(startup::connect(&socket)?);
            let _image_view = if !viewer
                && io::stdin().is_terminal()
                && ruwac_pty::image_offer::ssh_view::managed()
            {
                ssh_image_view::connection_tag()
                    .and_then(|tag| ruwac_pty::image_offer::ssh_view::Binding::hold(&tag))
                    .ok()
            } else {
                None
            };
            ruwac_tui::attach_with_role(&socket, session, window, viewer)?;
        }
        Some("rpc") => {
            if a.len() < 2 {
                return Err("rpc METHOD [--params JSON] [--idempotency KEY]".into());
            }
            let mut r = request(&a[1], json!({}));
            let mut i = 2;
            while i < a.len() {
                let value = a.get(i + 1).ok_or("option requires value")?;
                match a[i].as_str() {
                    "--params" => r.params = serde_json::from_str(value)?,
                    "--idempotency" => r.idempotency_key = Some(value.clone()),
                    _ => return Err("unknown rpc option".into()),
                }
                i += 2;
            }
            println!("{}", call(&r)?);
        }
        Some("request") => {
            let mut b = String::new();
            io::stdin()
                .take((ruwac_protocol::MAX_FRAME + 1) as u64)
                .read_to_string(&mut b)?;
            if b.len() > ruwac_protocol::MAX_FRAME {
                return Err("request exceeds 1 MiB".into());
            }
            let r: Request = serde_json::from_str(&b)?;
            println!("{}", call(&r)?);
        }
        Some("--internal-ssh-image-offer") if a.len() == 1 => {
            println!("{}", ssh_image_view::offer(&call)?);
        }
        Some("image-receive") => {
            if a.len() != 1 {
                return Err("image-receive reads a bounded SSH binary stdin transfer".into());
            }
            println!("{}", image_transfer::receive(&call)?);
        }
        Some("image-attach") => {
            if a.len() != 4 {
                return Err(
                    "image-attach pane_ID PNG PRIVATE_DIRECTORY (explicit local agent draft)"
                        .into(),
                );
            }
            println!("{}", image::attach(&a[1], &a[2], &a[3], &call)?);
        }
        Some("image-offer") => {
            if a.len() != 4 {
                return Err("image-offer pane_ID FOREGROUND_PID STAGED_PNG requires a live local control pipe".into());
            }
            println!("{}", nested_image::offer(&a[1], a[2].parse()?, &a[3], &call)?);
        }
        Some("image-stage") => {
            if a.len() != 3 {
                return Err("image-stage PNG PRIVATE_DIRECTORY".into());
            }
            let r = ruwac_clipboard::stage_png(
                std::path::Path::new(&a[1]),
                std::path::Path::new(&a[2]),
            )
            .map_err(io::Error::other)?;
            println!(
                "{}",
                json!({"path":r.path,"mime":"image/png","bytes":r.bytes,"sha256":r.sha256,"width":r.width,"height":r.height,"attached":false})
            );
        }
        Some("describe") => {
            if a.len() > 2 || (a.len() == 2 && a[1] != "--json") {
                return Err("describe takes only optional --json".into());
            }
            println!("{}", describe(call)?);
        }
        Some("health" | "version" | "capabilities" | "schema") => {
            if a.len() > 2 || (a.len() == 2 && a[1] != "--json") {
                return Err("discovery takes only optional --json".into());
            }
            println!("{}", call(&request(&a[0], json!({})))?);
        }
        Some("--help" | "help") | None => {
            println!(
                "ruwac codex-voice   Resume Codex inside a voice-enabled RUWAC SSH agent session"
            );
            println!(
                "Global short options: {}\nCommand short options: {}\nGUI short options: {}\nUse ruwac update -h for update short options (including -i install). Values after short options are literal; combined short options are not supported.",
                flags::help(flags::GLOBAL),
                flags::help(flags::CONTROL),
                flags::help(flags::DESKTOP)
            );
            if std::env::current_exe()
                .is_ok_and(|exe| ruwac_protocol::distribution_installation(&exe))
            {
                print_distribution_update_help();
            } else {
                println!(
                    "Updates (Fedora 44): ruwac update --check | --install | --rollback | --auto-check on|off|status | --auto-install on|off|status | --testing-bundles on|off|status.\nTesting bundle delivery is opt-in for Fedora 44 x86_64; source builds require development dependencies; --headless retains a CLI-only installation. No running processes are restarted."
                );
            }
            println!(
                "RUWAC\n  ruwac -ls [--json [--all-engines]]  # list persistent sessions\n  ruwac -wipe [NAME_OR_SESSION_ID] [--json]  # remove only dead windows/sessions\n  ruwac -S NAME -X COMMAND  # Screen control aliases; kill/quit close programs\n  ruwac -dmS NAME  # create a detached named session\n  ruwac -x NAME  # share an existing session (also -r)\n  ruwac -R NAME  # attach or create an exact named session\n  ruwac -S NAME  # create or attach a named terminal session\n  ruwac -r NAME_OR_SESSION_ID  # reattach an existing session\n  ruwac kill-session NAME_OR_SESSION_ID  # closes all programs in this session\n  tmux-style explicit-target controls: list-sessions; has-session/list-windows/new-window/next-window/previous-window/last-window -t SESSION; rename-window/select-window/split-window -t window_ID; select-pane/kill-pane/send-keys -t pane_ID (send-keys requires -l). See spec/RUWAC_MULTIPLEXER_COMMANDS.md for supported flags.\n  ruwac buffer set --session session_ID --text TEXT|--file UTF8_FILE\n  ruwac buffer show --session session_ID; buffer paste --id pane_ID\n  ruwac job list [--session session_ID] [--query TEXT] --json\n  ruwac job query --id pane_ID --json\n  ruwac workspace describe|list|saved [--json]\n  ruwac workspace events subscribe --types tab,focus,layout,rdp --json\n  ruwac workspace events poll --subscription subscription_ID --after CURSOR --limit 50 --json\n  ruwac workspace events unsubscribe --subscription subscription_ID --json\n  ruwac workspace save --name NAME --json\n  ruwac workspace open|restore --id workspace_ID --json\n  ruwac host list [--query TEXT] [--group GROUP] [--protocol SSH|RDP] [--favorites] [--limit 1..50] [--offset N --snapshot TOKEN] --json\n  ruwac host query --id endpoint_ID --json\n  ruwac rdp list --json\n  ruwac rdp query|reconnect|disconnect --id view_ID --json\n  ruwac rdp open --profile endpoint_ID [--activate] --json\n  ruwac workspace activate --id tab_ID --json\n  ruwac workspace focus --id view_ID --json\n  ruwac doctor [--desktop] [--terminal [--repair]] [--json]\n  ruwac --version  # also -v / -V\n  Short forms: -h help · ls/list/-l sessions · new NAME = -S NAME · kill NAME = kill-session NAME\n  ruwac engine status [--json]  # installed CLI and running engine, without starting it\n  ruwac engine activate [--json]  # select the installed engine for new sessions\n  ruwac engine new [--json]  # independent updated engine; preserves existing terminals\n  ruwac engine gui  # new GUI window on the separate updated engine\n  ruwac start  # starts/reuses a private persistent daemon\n  ruwac gui [--session session_ID]\n  ruwac session create --name NAME --detach --json\n  ruwac session list --json\n  ruwac pane list --session session_ID --json\n  ruwac pane send-text --id pane_ID --text TEXT --json\n  ruwac pane send-text --id pane_ID --file UTF8_FILE --json\n  ruwac pane send-key --id pane_ID --key Enter --json\n  ruwac pane capture --id pane_ID --lines 250 [--buffer active|primary] --json\n  ruwac pane wait --id pane_ID --contains TEXT --timeout-ms 5000 --json\n  ruwac --socket PATH serve\n  ruwac --socket PATH rpc METHOD --params JSON [--idempotency KEY]\n  ruwac --socket PATH request < request.json\n  ruwac --socket PATH attach --session session_ID [--window window_ID] [--viewer (-O)]\n  ruwac image-stage PNG PRIVATE_DIRECTORY\n  ruwac --socket PATH image-attach pane_ID PNG PRIVATE_DIRECTORY\n  ruwac --socket PATH health|version|capabilities|schema|describe\nRemote: ruwac --host SSH_HOST [--remote-binary PATH] [--socket REMOTE_PATH] COMMAND.\n  ruwac --host SSH_HOST describe\n  ruwac --host SSH_HOST pane send-text --id pane_ID --file LOCAL_UTF8_FILE\n  ruwac --host SSH_HOST attach --session session_ID [--window window_ID] [--viewer (-O)]\n  ruwac --host SSH_HOST image-attach pane_ID LOCAL_PNG REMOTE_PRIVATE_DIRECTORY\nHost/workspace/RDP commands address an already-running remote GUI with its explicit permissions. Uses existing SSH keys/config and verified host keys; no credential or agent forwarding. Without explicit --socket, the remote CLI selects its own private default.\nImage attachment: explicit local or SSH Codex draft; no automatic submission. No desktop clipboard or full Screen compatibility claim."
            );
        }
        _ => return Err("unknown command; use --help".into()),
    }
    Ok(())
}

#[cfg(test)]
mod named_session_tests {
    use super::*;

    #[test]
    fn short_options_create_identical_requests_and_keep_literal_text() {
        let mut short = vec!["pane", "send-text", "-i", "pane_fixture", "-t", "-j", "-j"]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        flags::normalize(&mut short);
        let request = named_request(&short).unwrap();
        assert_eq!(request.method, "pane.sendText");
        assert_eq!(request.params["pane"], "pane_fixture");
        assert_eq!(request.params["text"], "-j");
        let mut attach = vec!["-r".into(), "-s".into(), "session_fixture".into()];
        flags::normalize(&mut attach);
        assert_eq!(attach[1], "--session");
    }
    #[test]
    fn conventional_short_forms_map_to_existing_commands() {
        assert_eq!(alias("-v"), Some("--version"));
        assert_eq!(alias("-V"), Some("--version"));
        assert_eq!(alias("-h"), Some("--help"));
        assert_eq!(alias("ls"), Some("-ls"));
        assert_eq!(alias("new"), Some("-S"));
        assert_eq!(alias("kill"), Some("kill-session"));
        // Discovery and Screen flags keep their meaning.
        for kept in ["version", "-ls", "-S", "-r", "-x", "update", "gui"] {
            assert_eq!(alias(kept), None);
        }
    }

    #[test]
    fn readable_list_drops_terminal_controls_and_handles_empty() {
        let text = session_listing(&json!({"result":[{"name":"demo\u{001b}[2J\n", "id":"session_test", "windows":["w"], "restored":false}]})).unwrap();
        assert!(!text.contains('\u{1b}'));
        assert!(text.contains("session_test"));
        assert!(
            session_listing(&json!({"result":[]}))
                .unwrap()
                .contains("No RUWAC sessions")
        );
        assert!(session_listing(&json!({"result":{}})).is_err());
    }

    #[test]
    fn exact_name_or_new_session() {
        let reply = json!({"result": [{"id": "session_a", "name": "d"}, {"id": "session_b", "name": "daily"}]});
        assert_eq!(
            named_session_id(&reply, "d").unwrap(),
            Some("session_a".into())
        );
        assert_eq!(named_session_id(&reply, "D").unwrap(), None);
        assert_eq!(named_session_id(&reply, "new").unwrap(), None);
    }

    #[test]
    fn exact_id_selects_one_of_duplicate_names_and_stale_id_never_becomes_name() {
        let a = ruwac_protocol::id("session");
        let b = ruwac_protocol::id("session");
        let missing = ruwac_protocol::id("session");
        let reply = json!({"result":[{"id":a,"name":"Terminal"},{"id":b,"name":"Terminal"},{"id":"session_test","name":missing}]});
        assert!(named_session_id(&reply, "Terminal").is_err());
        assert_eq!(named_session_id(&reply, &a).unwrap(), Some(a));
        assert_eq!(named_session_id(&reply, &b).unwrap(), Some(b));
        assert_eq!(named_session_id(&reply, &missing).unwrap(), None);
    }

    #[test]
    fn ambiguous_or_malformed_sessions_are_rejected() {
        assert!(
            named_session_id(
                &json!({"result": [{"id":"a","name":"d"},{"id":"b","name":"d"}]}),
                "d"
            )
            .is_err()
        );
        assert!(named_session_id(&json!({"error": "failed"}), "d").is_err());
        assert!(named_session_id(&json!({"result": [{"name":"d"}]}), "d").is_err());
    }
}
