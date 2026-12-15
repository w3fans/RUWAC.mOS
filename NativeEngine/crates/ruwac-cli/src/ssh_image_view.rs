//! Correlate a managed SSH attach with channels on that same OpenSSH master.
use ruwac_protocol::{Request, request};
use ruwac_pty::{attachment, image_offer};
use serde_json::{Value, json};
use std::{
    io::{self, Read, Write},
    net::IpAddr,
    time::{Duration, Instant},
};

pub fn connection_tag() -> io::Result<String> {
    let env = std::env::var("SSH_CONNECTION")
        .map_err(|_| io::Error::other("SSH clipboard requires the original connection"))?;
    let fields: Vec<_> = env.split_whitespace().take(5).collect();
    let [client, client_port, server, server_port] = fields.as_slice() else {
        return Err(io::Error::other(
            "SSH clipboard connection identity unavailable",
        ));
    };
    let invalid = |_| io::Error::other("Invalid SSH clipboard endpoint");
    let client = client.parse::<IpAddr>().map_err(invalid)?;
    let server = server.parse::<IpAddr>().map_err(invalid)?;
    let invalid = |_| io::Error::other("Invalid SSH clipboard port");
    let client_port = client_port.parse::<u16>().map_err(invalid)?;
    let server_port = server_port.parse::<u16>().map_err(invalid)?;
    let binding = format!("{client} {client_port} {server} {server_port}");
    Ok(ruwac_clipboard::digest(binding.as_bytes()))
}

/// Offer a validated, already-uploaded PNG to the TUI on this connection.
/// Its next Ctrl+V chooses the actual pane. Return success only after seeing
/// a new image marker in that pane's Kimi draft.
pub fn offer(call: &impl Fn(&Request) -> io::Result<Value>) -> io::Result<Value> {
    let target = image_offer::ssh_view::lookup(&connection_tag()?)?;
    let offer = image_offer::Offer::for_provider(target)?;
    println!("RUWAC_SSH_IMAGE_READY");
    io::stdout().flush()?;
    let mut stream = offer
        .accept(|| true)?
        .ok_or_else(|| io::Error::other("Original SSH terminal did not claim the PNG"))?;
    let client_request: Value =
        serde_json::from_slice(&image_offer::receive(&mut stream, || true)?)?;
    if client_request != json!({"version":1,"kind":"local-image"}) {
        return Err(io::Error::other(
            "SSH terminal clipboard handoff was rejected",
        ));
    }
    // Capture the active TUI pane before the upload path is available.
    let mut input = Vec::new();
    io::stdin().lock().take(4097).read_to_end(&mut input)?;
    if input.is_empty() || input.len() > 4096 || !image_offer::consumer_live(&stream) {
        return Err(io::Error::other(
            "Original SSH draft changed during image upload",
        ));
    }
    let path: String = serde_json::from_slice(&input)?;
    attachment::validate_file(&path)?;
    image_offer::send(
        &mut stream,
        &serde_json::to_vec(&json!({"version":1,"path":path}))?,
    )?;
    let reply: Value = serde_json::from_slice(&image_offer::receive(&mut stream, || true)?)?;
    if reply["version"] != 1
        || reply["adapter"] != "kimi"
        || reply["queued"] != true
        || reply["submitted"] != false
    {
        return Err(io::Error::other(
            "Selected SSH view did not queue a Kimi draft image",
        ));
    }
    let missing = || io::Error::other("Kimi draft attachment target is unavailable");
    let pane = reply["pane"]
        .as_str()
        .filter(|p| ruwac_protocol::valid_id(p, "pane"))
        .ok_or_else(missing)?;
    let pid = reply["foreground_pid"]
        .as_u64()
        .filter(|p| *p > 0)
        .ok_or_else(missing)?;
    let before = reply["draft_image_before"].as_u64().ok_or_else(missing)?;
    let deadline = Instant::now() + image_offer::LEASE;
    while target.live() && Instant::now() < deadline {
        let job = call(&request("job.query", json!({"pane":pane})))?;
        if job["result"]["foreground"]["pid"].as_u64() != Some(pid)
            || job["result"]["selected"] != true
        {
            break;
        }
        let screen = call(&request("pane.capture", json!({"pane":pane,"lines":100})))?;
        let text = screen["result"]["text"].as_str().unwrap_or("");
        if attachment::kimi_draft_image(text).is_some_and(|last| last > before) {
            return Ok(
                json!({"adapter":"kimi","draft_attachment_observed":true,"submitted":false}),
            );
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    Err(io::Error::other(
        "Kimi did not confirm a new draft image in the original SSH pane",
    ))
}
