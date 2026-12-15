//! Guarded draft attachment to the current pane, without submitting a turn.
use crate::{Error, Result, State};
use ruwac_pty::{
    Pty, attachment,
    image_offer::{LEASE, Offer, Process, Worker, provider},
};
use serde_json::{Value, json};
use std::{
    fs::File,
    io::Read,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

pub(super) struct PendingImage {
    pane: String,
    group: i32,
    keep: Arc<AtomicBool>,
}

impl Drop for PendingImage {
    fn drop(&mut self) {
        self.keep.store(false, Ordering::Release);
    }
}

impl State {
    pub(super) fn refresh_provider_images(&mut self) {
        self.provider_images.retain(|pending| {
            Arc::strong_count(&pending.keep) > 1
                && self.panes.get(&pending.pane).is_some_and(|p| {
                    let w = &self.windows[&p.window];
                    let s = &self.sessions[&w.session];
                    s.active == w.id
                        && w.active == p.id
                        && p.live_pty()
                            .is_ok_and(|pty| pty.foreground_group() == Some(pending.group))
                })
        });
    }

    pub(super) fn attach_image(&mut self, v: &Value) -> Result<Value> {
        let desktop_clipboard = v.get("desktop_clipboard") == Some(&Value::Bool(true));
        if v.as_object()
            .is_none_or(|o| o.len() != 3 + usize::from(desktop_clipboard))
            || v.get("desktop_clipboard").is_some() && !desktop_clipboard
        {
            return Err(Error::new(
                "INVALID_PARAMS",
                "pane, path and foreground_pid required",
            ));
        }
        let p = self.pane(v)?;
        let path = crate::text(v, "path")?;
        let file = attachment::open_image(&path).map_err(|e| {
            Error::new(
                if e.kind() == std::io::ErrorKind::InvalidInput {
                    "INVALID_PATH"
                } else {
                    "INVALID_IMAGE"
                },
                e.to_string(),
            )
        })?;
        let w = &self.windows[&p.window];
        let s = &self.sessions[&w.session];
        let pty = p.live_pty()?;
        let group = pty
            .foreground_group()
            .filter(|g| *g > 0)
            .ok_or_else(|| Error::new("STALE_TARGET", "foreground unavailable"))?;
        let (agent, agent_pid) = attachment::foreground_provider_process(group as u32)
            .ok_or_else(|| Error::new("STALE_TARGET", "live same-user image provider required"))?;
        let screen = p.term.capture(100);
        let ready = if agent == attachment::Agent::Kimi {
            attachment::kimi_draft_image(&screen).is_some()
        } else {
            attachment::ready(agent, &screen)
        };
        if v["foreground_pid"].as_i64() != Some(group as i64)
            || w.active != p.id
            || s.active != w.id
            || !ready
            || !p.term.paste()
            || pty.foreground_group() != Some(group)
        {
            return Err(Error::new(
                "STALE_TARGET",
                "selected live foreground agent with a ready composer required",
            ));
        }
        let receipt = json!({"pane":p.id,"queued":true,"attached":false,"submitted":false,
                            "adapter":agent.name(),"foreground_pid":group});
        if agent == attachment::Agent::Kimi {
            let process = Process::read(agent_pid)
                .map_err(|_| Error::new("STALE_TARGET", "Kimi foreground changed"))?;
            if provider::enabled(process) {
                let pending = queue_provider_image(pty, p.id.clone(), process, group, file)?;
                self.provider_images.push(pending);
            } else if desktop_clipboard {
                queue_kimi_key(pty, process, group, Arc::new(AtomicBool::new(true)))?;
            } else {
                return Err(Error::new(
                    "UNSUPPORTED_TARGET",
                    "Kimi needs its managed headless clipboard helper",
                ));
            }
        } else {
            pty.send(format!("\x1b[200~{path}\x1b[201~").into_bytes())
                .map_err(|e| Error::new("BACKPRESSURE", e))?;
        }
        Ok(receipt)
    }
}

fn queue_provider_image(
    pty: &Pty,
    pane: String,
    process: Process,
    group: i32,
    file: File,
) -> Result<PendingImage> {
    let unavailable = |e: std::io::Error| Error::new("CLIPBOARD_UNAVAILABLE", e.to_string());
    let worker = Worker::reserve().map_err(unavailable)?;
    let offer = Offer::for_provider(process).map_err(unavailable)?;
    let foreground = pty.foreground_guard(group).map_err(unavailable)?;
    let pending = PendingImage {
        pane,
        group,
        keep: Arc::new(AtomicBool::new(true)),
    };
    let keep = pending.keep.clone();
    std::thread::Builder::new()
        .name("ruwac-image-clipboard".into())
        .spawn(move || {
            let _worker = worker;
            let mut png = Vec::new();
            if file
                .take(provider::MAX_PNG as u64 + 1)
                .read_to_end(&mut png)
                .is_ok()
            {
                let _ =
                    provider::serve(offer, &png, || keep.load(Ordering::Acquire) && foreground());
            }
        })
        .map_err(unavailable)?;
    queue_kimi_key(pty, process, group, pending.keep.clone())?;
    Ok(pending)
}

fn queue_kimi_key(pty: &Pty, process: Process, group: i32, keep: Arc<AtomicBool>) -> Result<()> {
    let until = Instant::now() + LEASE;
    let at_write = pty
        .foreground_guard(group)
        .map_err(|e| Error::new("CLIPBOARD_UNAVAILABLE", e.to_string()))?;
    if pty.foreground_group() != Some(group) || !process.live() {
        return Err(Error::new("STALE_TARGET", "Kimi foreground changed"));
    }
    pty.send_guarded(vec![0x16], move || {
        keep.load(Ordering::Acquire)
            && Instant::now() < until
            && at_write()
            && process.live()
            && attachment::foreground_provider_process(group as u32)
                == Some((attachment::Agent::Kimi, process.pid))
    })
    .map_err(|e| Error::new("BACKPRESSURE", e))?;
    Ok(())
}
