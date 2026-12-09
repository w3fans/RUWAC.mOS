#!/usr/bin/env python3
"""Exercise the built Mac helper against an isolated real OpenSSH server."""
import getpass
import json
import os
import pathlib
import selectors
import socket
import subprocess
import sys
import tempfile
import threading
import time

def free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


class Forwarder:
    def __init__(self, destination):
        self.destination = destination
        self.delay = 0.015
        self.connection = None
        self.socket = socket.socket()
        self.socket.bind(("127.0.0.1", 0))
        self.port = self.socket.getsockname()[1]
        self.socket.listen(8)
        threading.Thread(target=self.accept, daemon=True).start()

    def accept(self):
        while True:
            try:
                client, _ = self.socket.accept()
                upstream = socket.create_connection(("127.0.0.1", self.destination))
            except OSError:
                return
            self.connection = (client, upstream)
            for a, b in ((client, upstream), (upstream, client)):
                threading.Thread(target=self.pipe, args=(a, b), daemon=True).start()

    def disconnect(self):
        connection, self.connection = self.connection, None
        assert connection is not None, "There is no active SSH transport to disconnect"
        for endpoint in connection:
            endpoint.shutdown(socket.SHUT_RDWR)

    def pipe(self, source, destination):
        try:
            while data := source.recv(16384):
                if self.delay:
                    time.sleep(self.delay)
                destination.sendall(data)
        except OSError:
            pass
        finally:
            try:
                destination.shutdown(socket.SHUT_WR)
            except OSError:
                pass


def run(binary, profile, state, action, pause=False, on_progress=None, **fields):
    env = dict(os.environ, XDG_STATE_HOME=str(state))
    with subprocess.Popen([binary], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL, env=env) as worker:
        worker.stdin.write((json.dumps({"profile": profile, "action": action, **fields}) + "\n").encode())
        worker.stdin.flush()
        with selectors.DefaultSelector() as selector:
            selector.register(worker.stdout, selectors.EVENT_READ)
            deadline = time.monotonic() + 115
            lines = bytearray()
            while time.monotonic() < deadline:
                if not selector.select(1):
                    continue
                block = os.read(worker.stdout.fileno(), 8192)
                if not block:
                    break
                lines.extend(block)
                while b"\n" in lines:
                    line, _, pending = lines.partition(b"\n")
                    lines = bytearray(pending)
                    event = json.loads(line)
                    if event["kind"] == "progress" and event["bytes"] > 0:
                        if pause:
                            worker.stdin.close()
                            pause = False
                        if on_progress is not None:
                            on_progress(event["bytes"])
                            on_progress = None
                    if event["kind"] in ("complete", "error"):
                        worker.wait(timeout=10)
                        return event
        worker.kill()
        raise AssertionError(f"transfer emitted no result: {action}")


def must_complete(event):
    assert event["kind"] == "complete", event
    return event["result"]


def verify_disconnected_upload(binary, profile, state, relay, source, destination):
    original = b"original destination"
    destination.write_bytes(original)
    dropped = False

    def disconnect(bytes_sent):
        nonlocal dropped
        assert 0 < bytes_sent < source.stat().st_size, "Transfer was not interrupted mid-upload"
        relay.disconnect()
        dropped = True

    relay.delay = 0.015
    event = run(binary, profile, state, "start", on_progress=disconnect,
                local=str(source), remote=str(destination), upload=True, overwrite=True)
    assert dropped and event["kind"] == "error", event
    assert destination.read_bytes() == original, "Disconnect replaced the original destination"

    relay.delay = 0
    jobs = must_complete(run(binary, profile, state, "list"))["jobs"]
    job, = jobs
    assert job["eligible"] and job["kind"] == "sftp", job
    receipt = must_complete(run(binary, profile, state, "resume", id=job["id"]))["receipt"]
    assert 0 < receipt["resumed_from"] < source.stat().st_size, receipt
    assert destination.read_bytes() == source.read_bytes()
    assert must_complete(run(binary, profile, state, "list"))["jobs"] == []
    print("SFTP overwrite resumed after a TCP disconnect and preserved the original until commit.")


def verify(binary, recovery_test=None):
    temporary_root = "/private/tmp" if sys.platform == "darwin" else None
    with tempfile.TemporaryDirectory(prefix="ruwac-files-", dir=temporary_root) as temporary:
        root = pathlib.Path(temporary)
        host, identity = root / "host", root / "identity"
        for key in (host, identity):
            subprocess.run(["/usr/bin/ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", str(key)], check=True)
        username = getpass.getuser()
        authorized = root / "authorized"
        authorized.write_text(identity.with_suffix(".pub").read_text())
        port = free_port()
        configuration = root / "sshd.conf"
        configuration.write_text(f"""Port {port}
ListenAddress 127.0.0.1
PidFile {root}/pid
HostKey {host}
AuthorizedKeysFile {authorized}
AllowUsers {username}
StrictModes no
PasswordAuthentication no
KbdInteractiveAuthentication no
PubkeyAuthentication yes
UsePAM no
PermitRootLogin no
DisableForwarding yes
PermitTTY no
PrintMotd no
Subsystem sftp internal-sftp
SetEnv PATH=/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin
""")
        with (root / "server.log").open("wb") as log:
            server = subprocess.Popen(["/usr/sbin/sshd", "-D", "-e", "-f", str(configuration)],
                                      stdin=subprocess.DEVNULL, stdout=log, stderr=log)
            try:
                for _ in range(100):
                    if server.poll() is not None:
                        raise AssertionError(f"OpenSSH fixture exited: {server.returncode}")
                    try:
                        with socket.create_connection(("127.0.0.1", port), timeout=0.1):
                            break
                    except OSError:
                        time.sleep(0.03)
                relay = Forwarder(port)
                try:
                    address = f"[127.0.0.1]:{relay.port}"
                    host_fields = host.with_suffix(".pub").read_text().split()[:2]
                    known = root / "known"
                    known.write_text(address + " " + " ".join(host_fields) + "\n")
                    profile = {"id": "mac-loopback", "server": "127.0.0.1", "port": relay.port, "username": username,
                               "preferences": {"identity_file": str(identity), "known_hosts": str(known)}}
                    state = root / "state"
                    source, remote, restored = [root / name for name in ("from Mac", "on server", "returned")]
                    source.write_bytes(os.urandom(8 * 1024 * 1024))
                    arguments = dict(local=str(source), remote=str(remote), upload=True, overwrite=False)
                    paused = run(binary, profile, state, "start", pause=True, **arguments)
                    assert paused["kind"] == "error" and "paused" in paused["message"].lower(), paused
                    assert not remote.exists()
                    jobs = must_complete(run(binary, profile, state, "list"))["jobs"]
                    assert len(jobs) == 1 and jobs[0]["eligible"] and jobs[0]["kind"] == "sftp", jobs

                    # Changing the route in the profile must not make this job resumable.
                    changed = dict(profile, port=port)
                    changed_jobs = must_complete(run(binary, changed, state, "list"))["jobs"]
                    assert len(changed_jobs) == 1 and not changed_jobs[0]["eligible"]
                    relay.delay = 0
                    resumed = must_complete(run(binary, profile, state, "resume", id=jobs[0]["id"]))
                    assert 0 < resumed["receipt"]["resumed_from"] < source.stat().st_size, resumed
                    assert "local_destination" not in resumed["receipt"]
                    assert remote.read_bytes() == source.read_bytes()
                    assert must_complete(run(binary, profile, state, "list"))["jobs"] == []
                    refused = run(binary, profile, state, "start", **arguments)
                    assert refused["kind"] == "error" and "overwrite" in refused["message"].lower(), refused
                    download = dict(local=str(restored), remote=str(remote), upload=False, overwrite=False)
                    relay.delay = 0.012
                    assert run(binary, profile, state, "start", pause=True, **download)["kind"] == "error"
                    relay.delay = 0
                    jobs = must_complete(run(binary, profile, state, "list"))["jobs"]
                    resumed = must_complete(run(binary, profile, state, "resume", id=jobs[0]["id"]))
                    assert 0 < resumed["receipt"]["resumed_from"] < source.stat().st_size, resumed
                    assert resumed["receipt"]["local_destination"] == str(restored.resolve())
                    assert restored.read_bytes() == source.read_bytes()
                    print("SFTP upload and download resumed from verified nonzero offsets; destination protection passed.")

                    verify_disconnected_upload(binary, profile, state, relay, source,
                                               root / "transport-disconnect destination")

                    local_tree = root / "tree from Mac"
                    local_tree.mkdir()
                    (local_tree / "quoted ' name").write_text("mac to server")
                    (local_tree / "empty").mkdir()
                    target_tree = root / "tree on server"
                    args = dict(local=str(local_tree), remote=str(target_tree), upload=True, overwrite=False)
                    uploaded = must_complete(run(binary, profile, state, "rsync", **args))
                    assert "local_destination" not in uploaded["receipt"]
                    assert (target_tree / "quoted ' name").read_text() == "mac to server"
                    assert (target_tree / "empty").is_dir()
                    restored_tree = root / "tree returned"
                    downloaded = must_complete(run(binary, profile, state, "rsync", local=str(restored_tree),
                                                   remote=str(target_tree), upload=False, overwrite=False))
                    assert downloaded["receipt"]["local_destination"] == str(restored_tree.resolve())
                    assert (restored_tree / "quoted ' name").read_text() == "mac to server"
                    assert run(binary, profile, state, "rsync", **args)["kind"] == "error"
                    print("Staged rsync directory copies passed in both directions with a literal quoted file name.")

                    if recovery_test:
                        original = root / "recovery destination"
                        original.write_text("original contents")
                        (root / "recovery source").write_text("new contents")
                        recovery_env = dict(os.environ, XDG_STATE_HOME=str(state),
                                            RUWAC_FIXTURE_SSH_PROFILE=json.dumps(profile),
                                            RUWAC_FIXTURE_ROOT=str(root))
                        interrupt = subprocess.run([recovery_test, "--ignored", "--exact",
                                                    "files_rsync::tests::loopback_interrupts_after_moving_backup"],
                                                   env=recovery_env, capture_output=True, timeout=115)
                        assert interrupt.returncode == 75, interrupt.stdout.decode(errors="replace")
                        assert not original.exists()
                        jobs = must_complete(run(binary, profile, state, "list"))["jobs"]
                        assert len(jobs) == 1 and jobs[0]["phase"] == "backup-moved", jobs
                        must_complete(run(binary, profile, state, "recover", id=jobs[0]["id"]))
                        assert original.read_text() == "original contents"
                        assert must_complete(run(binary, profile, state, "list"))["jobs"] == []
                        print("Recovered a verified original destination after terminating rsync at the backup boundary.")
                finally:
                    relay.socket.close()
            finally:
                server.terminate()
                server.wait(timeout=10)


if __name__ == "__main__":
    verify(*sys.argv[1:])
