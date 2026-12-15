pub mod attachment;
pub mod image_offer;
pub mod platform;
pub mod shell;
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize};
use std::{
    io::{Read, Write},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    sync::{Arc, Mutex, mpsc},
    thread,
};
struct Input {
    bytes: Vec<u8>,
    allowed: Option<Box<dyn FnOnce() -> bool + Send>>,
}
pub struct Pty {
    pub pid: u32,
    master: Box<dyn MasterPty + Send>,
    input: Option<mpsc::SyncSender<Input>>,
    child: Arc<Mutex<Box<dyn Child + Send + Sync>>>,
}
impl Pty {
    pub fn spawn(
        argv: &[String],
        rows: u16,
        cols: u16,
        output: impl FnMut(Vec<u8>) + Send + 'static,
    ) -> Result<Self, String> {
        if argv.is_empty() || argv.iter().any(|s| s.contains('\0')) {
            return Err("argv must be a nonempty NUL-free array".into());
        }
        let pair = portable_pty::native_pty_system()
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| e.to_string())?;
        // XON/XOFF flow control off: Ctrl+S reaches the program (e.g. bash's
        // forward history search) instead of silently freezing the pane's
        // output until Ctrl+Q. Programs may still enable it with `stty ixon`.
        if let Some(fd) = pair.master.as_raw_fd() {
            disable_flow_control(fd);
        }
        let mut reader = pair.master.try_clone_reader().map_err(|e| e.to_string())?;
        // Keep a separately owned descriptor for readiness checks. The master's
        // original descriptor may close/reuse when a pane is dropped.
        let descriptor = pair
            .master
            .as_raw_fd()
            .ok_or("PTY descriptor unavailable")?;
        let descriptor = unsafe { libc::fcntl(descriptor, libc::F_DUPFD_CLOEXEC, 0) };
        if descriptor < 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let readiness = unsafe { OwnedFd::from_raw_fd(descriptor) };
        let mut writer = pair.master.take_writer().map_err(|e| e.to_string())?;
        let mut cmd = CommandBuilder::new(&argv[0]);
        cmd.args(&argv[1..]);
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        // The daemon may have been started by a noninteractive, colourless
        // launcher. A new interactive terminal has its own colour capability.
        // Explicit child commands can still opt out with `env NO_COLOR=1 ...`.
        cmd.env_remove("NO_COLOR");
        cmd.env_remove("BASH_ENV");
        cmd.env_remove("ENV");
        // Checkpoint selection belongs to the engine/frontend that starts it.
        // A shell launching an independent or test daemon must not reuse this
        // engine's checkpoint. Keep RUWAC_SOCKET for ordinary client routing.
        cmd.env_remove("RUWAC_STATE_FILE");
        let child = pair.slave.spawn_command(cmd).map_err(|e| e.to_string())?;
        let pid = child.process_id().ok_or("child PID unavailable")?;
        drop(pair.slave);
        let (tx, rx) = mpsc::sync_channel::<Input>(64);
        // Own the child before starting the workers so a failed spawn reaps it.
        let pty = Self {
            pid,
            master: pair.master,
            input: Some(tx),
            child: Arc::new(Mutex::new(child)),
        };
        let writer_worker = move || {
            while let Ok(input) = rx.recv() {
                if !input.allowed.is_none_or(|allowed| allowed()) {
                    continue;
                }
                if writer
                    .write_all(&input.bytes)
                    .and_then(|_| writer.flush())
                    .is_err()
                {
                    break;
                }
            }
        };
        thread::Builder::new()
            .spawn(writer_worker)
            .map_err(|e| format!("could not start PTY writer: {e}"))?;
        let reader_child = pty.child.clone();
        let reader_worker = move || {
            let mut output = output;
            let mut b = [0; 8192];
            let mut drained = 0usize;
            loop {
                let exited = reader_child
                    .lock()
                    .unwrap()
                    .try_wait()
                    .ok()
                    .flatten()
                    .is_some();
                let mut poll = libc::pollfd {
                    fd: readiness.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                let ready = unsafe { libc::poll(&mut poll, 1, if exited { 0 } else { 100 }) };
                if ready < 0 {
                    if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    if exited {
                        break;
                    }
                    thread::sleep(std::time::Duration::from_millis(100));
                    continue;
                }
                if ready == 0 {
                    if exited {
                        break;
                    }
                    continue;
                }
                let n = match reader.read(&mut b) {
                    Ok(n) => n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
                    Err(_) => 0,
                };
                if n == 0 {
                    if exited {
                        break;
                    }
                    // A live process can close and later reopen its terminal.
                    // Retry without spinning on POLLHUP or declaring it ended.
                    thread::sleep(std::time::Duration::from_millis(100));
                    continue;
                }
                output(b[..n].to_vec());
                if exited {
                    drained += n;
                    // An inherited writer must not keep a pane alive forever
                    // by continuously producing new output.
                    if drained >= 8 * 1024 * 1024 {
                        break;
                    }
                }
            }
            // One reader serializes all output and reports end only after its
            // final drain. No callback can publish data after this event.
            output(Vec::new());
        };
        thread::Builder::new()
            .spawn(reader_worker)
            .map_err(|e| format!("could not start PTY reader: {e}"))?;
        Ok(pty)
    }
    /// Recheck kernel foreground ownership in a short off-actor delivery.
    pub fn foreground_guard(
        &self,
        group: i32,
    ) -> std::io::Result<impl Fn() -> bool + Send + use<>> {
        let master = self
            .master
            .as_raw_fd()
            .ok_or_else(|| std::io::Error::other("PTY foreground descriptor unavailable"))?;
        let fd = unsafe { libc::fcntl(master, libc::F_DUPFD_CLOEXEC, 0) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        Ok(move || unsafe { libc::tcgetpgrp(fd.as_raw_fd()) == group })
    }
    pub fn foreground_group(&self) -> Option<i32> {
        self.master.process_group_leader()
    }
    pub fn send(&self, bytes: Vec<u8>) -> Result<(), String> {
        self.queue_input(Input {
            bytes,
            allowed: None,
        })
    }

    /// Check deferred clipboard input again at the actual PTY write boundary.
    pub fn send_guarded(
        &self,
        bytes: Vec<u8>,
        allowed: impl FnOnce() -> bool + Send + 'static,
    ) -> Result<(), String> {
        self.queue_input(Input {
            bytes,
            allowed: Some(Box::new(allowed)),
        })
    }

    fn queue_input(&self, input: Input) -> Result<(), String> {
        self.input
            .as_ref()
            .ok_or("pane closed")?
            .try_send(input)
            .map_err(|e| e.to_string())
    }
    pub fn resize(&self, rows: u16, cols: u16) -> Result<(), String> {
        self.master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| e.to_string())
    }
    pub fn exit_code(&self) -> Option<u32> {
        self.child
            .lock()
            .unwrap()
            .try_wait()
            .ok()
            .flatten()
            .map(|s| s.exit_code())
    }
    pub fn exited(&self) -> bool {
        self.child
            .lock()
            .unwrap()
            .try_wait()
            .ok()
            .flatten()
            .is_some()
    }
}
impl Drop for Pty {
    fn drop(&mut self) {
        self.input.take();
        let child = self.child.clone();
        let pid = self.pid;
        let fg = self
            .master
            .process_group_leader()
            .filter(|fg| unsafe { libc::getsid(*fg) == pid as i32 && libc::getpgid(*fg) == *fg });
        let mut c = child.lock().unwrap();
        if c.try_wait().ok().flatten().is_none() {
            // Only the process group established by this owned PTY child is signalled.
            unsafe {
                if let Some(fg) = fg {
                    libc::kill(-fg, libc::SIGTERM);
                }
                if libc::getpgid(pid as i32) == pid as i32 {
                    libc::kill(-(pid as i32), libc::SIGTERM);
                } else {
                    let _ = c.kill();
                }
            }
        }
        drop(c);
        let reap = move |child: Arc<Mutex<Box<dyn Child + Send + Sync>>>| {
            for _ in 0..20 {
                if child.lock().unwrap().try_wait().ok().flatten().is_some() {
                    break;
                }
                thread::sleep(std::time::Duration::from_millis(25));
            }
            let mut c = child.lock().unwrap();
            unsafe {
                if let Some(fg) = fg {
                    if libc::getsid(fg) == pid as i32 && libc::getpgid(fg) == fg {
                        libc::kill(-fg, libc::SIGKILL);
                    }
                }
            }
            if c.try_wait().ok().flatten().is_none() {
                unsafe {
                    if libc::getpgid(pid as i32) == pid as i32 {
                        libc::kill(-(pid as i32), libc::SIGKILL);
                    } else {
                        let _ = c.kill();
                    }
                }
            }
            let _ = c.wait();
        };
        let background_child = child.clone();
        if thread::Builder::new()
            .spawn(move || reap(background_child))
            .is_err()
        {
            reap(child);
        }
    }
}

fn disable_flow_control(fd: std::os::fd::RawFd) {
    unsafe {
        let mut t: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(fd, &mut t) == 0 {
            t.c_iflag &= !(libc::IXON | libc::IXOFF);
            libc::tcsetattr(fd, libc::TCSANOW, &t);
        }
    }
}
#[cfg(test)]
mod flow_control_tests {
    use super::*;
    use std::time::{Duration, Instant};
    #[test]
    fn guarded_input_is_rechecked_after_waiting_in_the_writer_queue() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let (events, received) = mpsc::channel();
        let pty = Pty::spawn(
            &[
                "/usr/bin/python3".into(),
                "-c".into(),
                "import sys, tty; tty.setraw(0); print('ready', flush=True); print(sys.stdin.buffer.readline().hex(), flush=True)".into(),
            ],
            24,
            80,
            move |data| { let _ = events.send(data); },
        ).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut output = Vec::new();
        while Instant::now() < deadline && !output.windows(5).any(|w| w == b"ready") {
            output.extend(received.recv_timeout(Duration::from_secs(2)).unwrap());
        }
        assert!(output.windows(5).any(|w| w == b"ready"));
        let (blocked, writer_ready) = mpsc::sync_channel(0);
        let (unblock, wait) = mpsc::sync_channel(0);
        pty.send_guarded(b"a".to_vec(), move || {
            blocked.send(()).is_ok() && wait.recv_timeout(Duration::from_secs(2)).is_ok()
        })
        .unwrap();
        writer_ready.recv_timeout(Duration::from_secs(2)).unwrap();
        let current = Arc::new(AtomicBool::new(true));
        let check = current.clone();
        pty.send_guarded(vec![0x16], move || check.load(Ordering::Acquire))
            .unwrap();
        pty.send(b"b\n".to_vec()).unwrap();
        current.store(false, Ordering::Release);
        unblock.send(()).unwrap();
        loop {
            let bytes = received.recv_timeout(Duration::from_secs(2)).unwrap();
            if bytes.is_empty() {
                break;
            }
            output.extend(bytes);
        }
        assert_eq!(output, b"ready\n61620a\n");
    }

    #[test]
    fn new_panes_start_without_xon_xoff() {
        let (events, received) = mpsc::channel();
        let _pty = Pty::spawn(
            &["/bin/sh".into(), "-c".into(), "stty -a; sleep 1".into()],
            24,
            80,
            move |data| {
                let _ = events.send(data);
            },
        )
        .unwrap();
        let mut out = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !String::from_utf8_lossy(&out).contains("ixon") {
            if let Ok(data) = received.recv_timeout(Duration::from_millis(100)) {
                out.extend(data);
            }
        }
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains("-ixon") && text.contains("-ixoff"), "{text}");
    }
}
#[cfg(test)]
fn fixture_python() -> String {
    std::env::var("RUWAC_TEST_PYTHON").unwrap_or_else(|_| "python3".into())
}

#[cfg(test)]
mod output_drain_tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn drains_final_bytes_before_one_end_and_ignores_inherited_writer() {
        let (events, received) = mpsc::channel();
        let mut first = true;
        let pty = Pty::spawn(
            &[
                fixture_python(),
                "-c".into(),
                "import os,signal,time; signal.signal(signal.SIGHUP,signal.SIG_IGN); os.write(1,b'A'*4096); child=os.fork(); (time.sleep(3),os.write(1,b'LATE_BACKGROUND'),os._exit(0)) if child==0 else None; os.write(1,b'B'*4096+b'FINAL'); os._exit(0)".into(),
            ],
            24,
            80,
            move |data| {
                if first && !data.is_empty() {
                    first = false;
                    // Model backpressure from the bounded daemon actor queue.
                    thread::sleep(Duration::from_millis(700));
                }
                let _ = events.send(data);
            },
        ).unwrap();
        let start = Instant::now();
        let mut chunks = Vec::new();
        let mut end_time = None;
        while start.elapsed() < Duration::from_secs(4) {
            match received.recv_timeout(Duration::from_millis(100)) {
                Ok(data) => {
                    if data.is_empty() && end_time.is_none() {
                        end_time = Some(start.elapsed());
                    }
                    chunks.push(data);
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => (),
            }
        }
        assert!(pty.exited());
        assert!(
            end_time.is_some_and(|t| t < Duration::from_secs(2)),
            "The pane must end while its descendant still holds the slave PTY"
        );
        let ends: Vec<_> = chunks
            .iter()
            .enumerate()
            .filter_map(|(i, b)| b.is_empty().then_some(i))
            .collect();
        assert_eq!(ends.len(), 1, "Exactly one terminal-end event is required");
        assert_eq!(
            ends[0] + 1,
            chunks.len(),
            "Output arrived after the terminal-end event"
        );
        let data = chunks[..ends[0]].concat();
        let mut expected = vec![b'A'; 4096];
        expected.extend(vec![b'B'; 4096]);
        expected.extend_from_slice(b"FINAL");
        assert_eq!(
            data, expected,
            "The complete child's final bytes must precede end"
        );
    }
    #[test]
    fn closing_standard_streams_waits_for_the_own_process_status() {
        let (events, received) = mpsc::channel();
        let pty = Pty::spawn(&[
            fixture_python(), "-c".into(),
            "import os,time; os.close(0); os.close(1); os.close(2); time.sleep(.5); os._exit(7)".into(),
        ],24,80,move |data| {let _=events.send(data);}).unwrap();
        assert!(
            matches!(
                received.recv_timeout(Duration::from_millis(200)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ),
            "Closed stdio must not be reported as process exit"
        );
        assert!(
            received
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .is_empty()
        );
        assert_eq!(pty.exit_code(), Some(7));
        assert!(matches!(
            received.recv_timeout(Duration::from_millis(200)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
    }

    #[test]
    fn final_bursts_of_different_sizes_are_complete_before_end() {
        for size in [1usize, 8191, 8192, 65537, 1024 * 1024] {
            let (events, received) = mpsc::channel();
            let pty=Pty::spawn(&[
                fixture_python(),"-c".into(),
                format!("import sys; sys.stdout.buffer.write(b'X'*{size}+b'FINAL'); sys.stdout.buffer.flush()"),
            ],24,80,move |data|{let _=events.send(data);}).unwrap();
            let mut data = Vec::new();
            loop {
                let chunk = received
                    .recv_timeout(Duration::from_secs(2))
                    .expect("Child output/end deadline");
                if chunk.is_empty() {
                    break;
                }
                data.extend(chunk);
            }
            assert_eq!(data.len(), size + 5);
            assert!(data[..size].iter().all(|b| *b == b'X'));
            assert_eq!(&data[size..], b"FINAL");
            assert_eq!(pty.exit_code(), Some(0));
            assert!(matches!(
                received.recv_timeout(Duration::from_millis(200)),
                Err(mpsc::RecvTimeoutError::Disconnected)
            ));
        }
    }

    #[test]
    fn a_continuous_inherited_writer_cannot_keep_the_pane_alive() {
        let (events, received) = mpsc::channel();
        let pty = Pty::spawn(
            &[
                fixture_python(),
                "-c".into(),
                r#"import os,signal
signal.signal(signal.SIGHUP,signal.SIG_IGN)
if os.fork()!=0:
    os._exit(0)
try:
    while True:
        os.write(1,b'Z'*8192)
except OSError:
    os._exit(0)
"#
                .into(),
            ],
            24,
            80,
            move |data| {
                let _ = events.send(data);
            },
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let data = received
                .recv_timeout(left)
                .expect("Continuous orphan writer did not end the pane");
            if data.is_empty() {
                break;
            }
        }
        assert_eq!(pty.exit_code(), Some(0));
        assert!(matches!(
            received.recv_timeout(Duration::from_millis(200)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
        drop(pty);
    }
    #[test]
    fn temporarily_closed_standard_streams_can_resume_output() {
        let (events, received) = mpsc::channel();
        let pty=Pty::spawn(&[
            fixture_python(),"-c".into(),
            r#"import os, sys, time
# Darwin can detach /dev/tty when the last slave descriptor closes.
tty = os.ttyname(0) if sys.platform == 'darwin' else '/dev/tty'
for fd in (0, 1, 2):
    os.close(fd)
time.sleep(.2)
fd = os.open(tty, os.O_WRONLY | os.O_NOCTTY)
os.write(fd, b'REOPENED')
os.close(fd)
os._exit(9)
"#.into(),
        ],24,80,move |data|{let _=events.send(data);}).unwrap();
        let mut output = Vec::new();
        loop {
            let chunk = received.recv_timeout(Duration::from_secs(2)).unwrap();
            if chunk.is_empty() {
                break;
            }
            output.extend(chunk);
        }
        assert_eq!(pty.exit_code(), Some(9));
        assert_eq!(output, b"REOPENED");
        assert!(matches!(
            received.recv_timeout(Duration::from_millis(200)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
    }
}
