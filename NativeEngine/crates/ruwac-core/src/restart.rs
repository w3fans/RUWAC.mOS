use super::State;
use ruwac_protocol::{Error, Result, TERMINAL_CHECKPOINT_SCHEMA_MAX, id};
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

const CONFIRMATION_LIFETIME: Duration = Duration::from_secs(60);

pub(super) struct Preview {
    owner: String,
    confirmation: String,
    deadline: Instant,
    impact: Value,
}

fn stale_confirmation() -> Error {
    Error::new(
        "STALE_CONFIRMATION",
        "Restart confirmation expired or its terminal impact changed; request a fresh preview",
    )
}

fn label(name: &str) -> String {
    let mut chars = name.chars();
    let mut display: String = chars
        .by_ref()
        .take(96)
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    if chars.next().is_some() {
        display.push('…');
    }
    display
}

impl State {
    fn restart_impact(&self) -> Value {
        let mut sessions = self.sessions.values().collect::<Vec<_>>();
        sessions.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        let sessions = sessions
            .into_iter()
            .map(|session| {
                let windows = session
                    .windows
                    .iter()
                    .map(|id| {
                        let window = &self.windows[id];
                        let panes = window
                            .panes
                            .iter()
                            .map(|id| {
                                let pane = &self.panes[id];
                                let live = pane.pty.as_ref().filter(|_| !pane.ended);
                                json!({"id": pane.id, "pid": live.map(|pty| pty.pid),
                           "foreground_group": live.and_then(|pty| pty.foreground_group())})
                            })
                            .collect::<Vec<_>>();
                        json!({"id": window.id, "name": label(&window.name), "panes": panes})
                    })
                    .collect::<Vec<_>>();
                json!({"id": session.id, "name": label(&session.name), "windows": windows})
            })
            .collect::<Vec<_>>();
        let mut clients = self.clients.iter().collect::<Vec<_>>();
        clients.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
        let clients = clients
            .into_iter()
            .map(|(id, client)| json!({"id": id, "session": client.session}))
            .collect::<Vec<_>>();
        json!({"sessions": sessions, "clients": clients})
    }

    pub(super) fn restart_preview(&mut self, params: &Value, client: &str) -> Result<Value> {
        if !params.is_null() && !params.as_object().is_some_and(|value| value.is_empty()) {
            return Err(Error::new(
                "INVALID_PARAMS",
                "Restart preview accepts no parameters",
            ));
        }
        let checkpoint = self
            .store
            .as_ref()
            .ok_or_else(|| {
                Error::new(
                    "CHECKPOINT",
                    "This engine has no persistent terminal history store",
                )
            })?
            .restart_path()
            .map_err(|error| Error::new("CHECKPOINT", error.to_string()))?;
        let path = checkpoint.to_str().ok_or_else(|| {
            Error::new(
                "CHECKPOINT",
                "The checkpoint path is not representable in the control protocol",
            )
        })?;
        let impact = self.restart_impact();
        let confirmation = id("restart");
        let preview = json!({"pid": std::process::id(), "version": env!("CARGO_PKG_VERSION"),
            "checkpoint": {"path": path, "max_schema": TERMINAL_CHECKPOINT_SCHEMA_MAX},
            "confirmation": confirmation, "expires_in_seconds": CONFIRMATION_LIFETIME.as_secs(),
            "sessions": impact["sessions"], "clients": impact["clients"],
            "attached_clients": self.clients.len()});
        self.restart = Some(Preview {
            owner: client.to_owned(),
            confirmation,
            deadline: Instant::now() + CONFIRMATION_LIFETIME,
            impact,
        });
        Ok(preview)
    }

    pub(super) fn abandon_restart(&mut self, client: &str) {
        if self
            .restart
            .as_ref()
            .is_some_and(|preview| preview.owner == client)
        {
            self.restart = None;
        }
    }

    pub(super) async fn stop_confirmed(
        &mut self,
        params: &Value,
        client: &str,
        reply: &oneshot::Sender<Result<Value>>,
    ) -> Result<Value> {
        if !params.as_object().is_some_and(|value| value.len() == 1)
            || params["confirmation"].as_str().is_none()
        {
            return Err(Error::new(
                "INVALID_PARAMS",
                "An exact restart confirmation is required",
            ));
        }
        let existing = self
            .restart
            .as_ref()
            .filter(|preview| {
                preview.owner == client && params["confirmation"] == preview.confirmation
            })
            .ok_or_else(stale_confirmation)?;
        if reply.is_closed() || Instant::now() >= existing.deadline {
            return Err(stale_confirmation());
        }
        let expected = self.restart.take().expect("confirmed preview exists");
        if self.restart_impact() != expected.impact {
            return Err(stale_confirmation());
        }
        // Even an unchanged revision needs a fresh durable write. A previous
        // checkpoint may have been removed or replaced since it was saved.
        self.write_checkpoint(true)
            .await
            .map_err(|error| Error::new("CHECKPOINT", error))?;
        // The serialized actor prevents pane or client mutations while it saves.
        // An external process may still change the PTY's foreground process group.
        if reply.is_closed() || self.restart_impact() != expected.impact {
            return Err(stale_confirmation());
        }
        Ok(json!({"stopped": true, "checkpoint_revision": self.checkpoint_revision}))
    }
}
