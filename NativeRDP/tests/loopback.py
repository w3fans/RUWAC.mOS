#!/usr/bin/env python3
"""Exercise the actual helper against the generated TLS/NLA RDP server."""

import hashlib
import json
import os
from pathlib import Path
import select
import shutil
import struct
import subprocess
import sys
import tempfile
import time
import zlib


def wait_for(operation, timeout=15):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = operation()
        if value:
            return value
        time.sleep(0.05)
    raise AssertionError("Timed out awaiting fixture state")


def read_json(file):
    try:
        return json.loads(file.read_text())
    except (FileNotFoundError, ValueError):
        return None


def atomic_json(file, data):
    staging = file.with_suffix(".new")
    staging.write_text(json.dumps(data))
    staging.replace(file)


class Worker:
    def __init__(self, executable, configuration):
        self.child = subprocess.Popen([executable], stdin=subprocess.PIPE, stdout=subprocess.PIPE, bufsize=0)
        self.buffer = bytearray()
        self.transport_generation = 0
        self.remote_graphics_available = False
        self.send(0, json.dumps(configuration).encode())

    def __enter__(self):
        return self

    def __exit__(self, *_):
        try:
            self.command(kind="close")
        except (BrokenPipeError, OSError):
            pass
        try:
            self.child.wait(timeout=3)
        except subprocess.TimeoutExpired:
            self.child.kill()
            self.child.wait(timeout=3)
        finally:
            self.child.stdin.close()
            self.child.stdout.close()

    def send(self, kind, body):
        self.child.stdin.write(struct.pack(">IB", len(body) + 1, kind) + body)

    def command(self, **body):
        self.send(0, json.dumps(body).encode())

    def next_packet(self, deadline):
        while time.monotonic() < deadline:
            if len(self.buffer) >= 4:
                length = struct.unpack_from(">I", self.buffer)[0]
                if length > 64 * 1024 * 1024 + 5 or length < 1:
                    raise AssertionError("Invalid packet length")
                if len(self.buffer) >= 4 + length:
                    kind = self.buffer[4]
                    body = bytes(self.buffer[5:4 + length])
                    del self.buffer[:4 + length]
                    return kind, json.loads(body) if kind == 0 else body
            remaining = max(0, deadline - time.monotonic())
            if not select.select([self.child.stdout], [], [], remaining)[0]:
                break
            data = os.read(self.child.stdout.fileno(), 65536)
            if not data:
                raise AssertionError("Worker ended before the expected packet")
            self.buffer.extend(data)
        raise AssertionError("Worker did not send the expected packet")

    def expect(self, predicate, timeout=15):
        deadline = time.monotonic() + timeout
        statuses = []
        try:
            while time.monotonic() < deadline:
                kind, value = self.next_packet(deadline)
                if kind == 0:
                    if "transportGeneration" in value:
                        self.transport_generation = value["transportGeneration"]
                        assert isinstance(value["remoteGraphicsAvailable"], bool)
                        self.remote_graphics_available = value["remoteGraphicsAvailable"]
                    statuses.append((value.get("phase"), self.transport_generation, value.get("message")))
                if predicate(kind, value):
                    return value
        except AssertionError as error:
            raise AssertionError(f"{error}; recent worker status: {statuses[-6:]}") from error
        raise AssertionError(f"Worker did not send the expected packet: {statuses[-6:]}")


def generated_png(red, green, blue):
    def chunk(kind, payload):
        return struct.pack(">I", len(payload)) + kind + payload + struct.pack(">I", zlib.crc32(kind + payload))

    row = bytes([0]) + bytes([red, green, blue, 255]) * 32
    header = struct.pack(">IIBBBBB", 32, 32, 8, 6, 0, 0, 0)
    return bytes.fromhex("89504e470d0a1a0a") + chunk(b"IHDR", header) + chunk(b"IDAT", zlib.compress(row * 32)) + chunk(b"IEND", b"")


def stop_server(server):
    server.terminate()
    try:
        server.wait(timeout=3)
    except subprocess.TimeoutExpired:
        server.kill()
        server.wait(timeout=3)


def verify_reconnect(worker_executable, server_executable, certificate_root, config, token):
    root = certificate_root / "reconnect"
    root.mkdir(mode=0o700)
    for name in ("cert.pem", "key.pem"):
        shutil.copyfile(certificate_root / name, root / name)
        (root / name).chmod(0o600)
    env = {**os.environ, "RUWAC_FIXTURE_HONOR_CLIENT_SIZE": "1", "RUWAC_FIXTURE_ANIMATE_FRAMES": "1"}
    server = subprocess.Popen([server_executable, str(root)], env=env, stdout=subprocess.DEVNULL)
    try:
        port = wait_for(lambda: read_json(root / "server-ready.json"))["ports"][0]
        trust = token.replace(f"@{config['port']}:", f"@{port}:")
        with Worker(worker_executable, {**config, "port": port, "trust": trust, "reconnect": True,
                                       "clipboard": False}) as client:
            client.expect(lambda kind, value: kind == 16 and struct.unpack_from(">HH", value) ==
                          (config["width"], config["height"]))
            size = (896, 560)
            client.command(kind="resize", width=size[0], height=size[1], scale=100)
            client.expect(lambda kind, value: kind == 16 and struct.unpack_from(">HH", value) == size)
            for cycle in range(1, 4):
                previous_generation = client.transport_generation
                atomic_json(root / "server-0-request.json", {"seq": cycle, "action": "drop_transport"})
                response = wait_for(lambda: (reply if (reply := read_json(root / "server-0-response.json"))
                                             and reply["seq"] == cycle else None))
                assert response["result"]["offered"], f"Could not drop fixture transport {cycle}"
                client.expect(lambda kind, value: kind == 0 and value.get("phase") == "connected"
                              and value["transportGeneration"] > previous_generation)
                for frame_index in range(1, 4):
                    frame = client.expect(lambda kind, value: kind == 16)
                    assert client.transport_generation > previous_generation
                    assert client.remote_graphics_available
                    dimensions = struct.unpack_from(">HH", frame)
                    assert dimensions == size and len(frame) == 4 + 4 * size[0] * size[1], (
                        cycle, frame_index, dimensions
                    )
        print("Verified the first decoded frames after three authenticated reconnects retain the resized desktop",
              flush=True)
    finally:
        stop_server(server)


def verify(worker_executable, server_executable):
    with tempfile.TemporaryDirectory(prefix="ruwac-rdp-fixture-") as directory:
        root = Path(directory)
        subprocess.run(
            ["/usr/bin/openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
             "-subj", "/CN=RUWAC generated test peer", "-addext", "subjectAltName=IP:127.0.0.1",
             "-out", str(root / "cert.pem"), "-keyout", str(root / "key.pem")],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True,
        )
        server = subprocess.Popen([server_executable, str(root)], stdout=subprocess.DEVNULL)
        try:
            fixture = wait_for(lambda: read_json(root / "server-ready.json"))
            port = fixture["ports"][0]
            config = dict(
                host="127.0.0.1", port=port, username="fixture", domain="",
                password="generated-local-only", reconnect=False, clipboard=True,
                width=640, height=480,
            )
            with Worker(worker_executable, config) as untrusted:
                review = untrusted.expect(lambda kind, value: kind == 0 and value.get("certificate"))
                token = review["certificate"]["token"]
                assert review["certificate"]["validNow"]
                assert not untrusted.remote_graphics_available
            print("Untrusted certificate surfaced for endpoint-bound approval", flush=True)

            with Worker(worker_executable, {**config, "trust": token}) as client:
                frame = client.expect(lambda kind, value: kind == 16)
                width, height = struct.unpack_from(">HH", frame)
                assert (width, height) == (320, 180) and len(frame) == 4 + 4 * width * height
                assert any(frame[4:])
                assert client.remote_graphics_available
                client.command(kind="focus", active=True)
                client.command(kind="key", scan=30, extended=False, down=True)
                client.command(kind="key", scan=30, extended=False, down=False)
                key_receipt = wait_for(lambda: read_json(root / f"input-{port}.keys.json"))
                assert key_receipt["events"][-2:] == [
                    {"code": 30, "down": True, "extended": False},
                    {"code": 30, "down": False, "extended": False},
                ]
                client.command(kind="pointer", x=31, y=42, action="left_down")
                client.command(kind="pointer", x=31, y=42, action="left_up")
                wait_for(lambda: read_json(root / f"input-{port}.mouse.json"))
                print("Verified authenticated framebuffer and keyboard/pointer delivery", flush=True)

                local = "RUWAC generated Mac clipboard λ".encode()
                client.send(1, local)
                local_hash = hashlib.sha256(local).hexdigest()
                wait_for(lambda: (read_json(root / "server-0-receipt.json") or {}).get("sha256") == local_hash)
                remote = "RUWAC generated server clipboard π".encode()
                (root / "remote.txt").write_bytes(remote)
                atomic_json(root / "server-0-request.json", {"seq": 1, "file": "remote.txt", "format": "text"})
                client.expect(lambda kind, value: kind == 1 and value == remote)
                print("Verified generated Unicode clipboard transfer in both directions", flush=True)

                outgoing_png = generated_png(1, 90, 231)
                incoming_png = generated_png(240, 14, 6)
                client.send(2, outgoing_png)
                pixel_hash = hashlib.sha256(bytes([1, 90, 231, 255]) * 32 * 32).hexdigest()
                clipboard_image = wait_for(lambda: (lambda receipt: receipt if receipt and
                    receipt.get("pixel_sha256") == pixel_hash else None)(read_json(root / "server-0-receipt.json")))
                assert (clipboard_image["width"], clipboard_image["height"]) == (32, 32)
                (root / "remote.png").write_bytes(incoming_png)
                atomic_json(root / "server-0-request.json", {"seq": 2, "file": "remote.png", "format": "png"})
                client.expect(lambda kind, value: kind == 2 and value == incoming_png)
                print("Verified generated PNG clipboard transfer in both directions", flush=True)

                client.command(kind="resize", width=640, height=480, scale=100)
                client.expect(lambda kind, value: kind == 16 and struct.unpack_from(">HH", value) == (640, 480))
                print("Verified negotiated dynamic desktop resizing", flush=True)
                layout_receipt = root / f"layout-{port}.json"
                for scale in (200, 100):
                    client.command(kind="resize", width=640, height=480, scale=scale)
                    expected_layout = dict(width=640, height=480, scale=scale, device_scale_valid=True)
                    wait_for(lambda: read_json(layout_receipt) == expected_layout)
                print("Verified 200% and 100% Display Control layouts at unchanged dimensions", flush=True)

            manual_port = fixture["ports"][1]
            manual_token = token.replace(f"@{port}:", f"@{manual_port}:")
            manual_config = {**config, "port": manual_port, "trust": manual_token, "clipboardPolicy": "manual"}
            with Worker(worker_executable, manual_config) as client:
                client.expect(lambda kind, value: kind == 16)
                client.command(kind="focus", active=True)
                secret_fixture = b"never auto-send this generated fixture"
                client.send(1, secret_fixture)
                time.sleep(0.25)
                assert not (root / "server-1-receipt.json").exists()
                client.command(kind="clipboard_send")
                client.send(1, b"explicit local fixture")
                expected_hash = hashlib.sha256(b"explicit local fixture").hexdigest()
                wait_for(lambda: (read_json(root / "server-1-receipt.json") or {}).get("sha256") == expected_hash)
                (root / "manual.txt").write_bytes(b"explicit remote fixture")
                atomic_json(root / "server-1-request.json", {"seq": 1, "file": "manual.txt", "format": "text"})
                wait_for(lambda: (read_json(root / "server-1-response.json") or {}).get("result", {}).get("offered"))
                time.sleep(0.25)
                assert not (root / "server-1-pending.json").exists()
                client.command(kind="clipboard_receive")
                client.expect(lambda kind, value: kind == 1 and value == b"explicit remote fixture")
                print("Verified manual policy waits for explicit clipboard actions", flush=True)
            verify_reconnect(worker_executable, server_executable, root, config, token)
        finally:
            stop_server(server)


if __name__ == "__main__":
    verify(*sys.argv[1:])
