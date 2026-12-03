#!/usr/bin/env python3
"""Verify explicit activation and existing terminal continuity on private sockets."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

from protocol import Client, eventually


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, type=Path)
    parser.add_argument("--legacy", type=Path)
    args = parser.parse_args()
    binary = args.binary.resolve()
    legacy = args.legacy.resolve() if args.legacy else None
    short_tmp = "/private/tmp" if sys.platform == "darwin" else None
    with tempfile.TemporaryDirectory(prefix="rwactivate-", dir=short_tmp) as directory:
        root = Path(directory)
        runtime = root / "run"
        state = root / "state"
        socket = runtime / "ruwac" / "control.sock"
        runtime.mkdir(mode=0o700)
        socket.parent.mkdir(mode=0o700)
        state.mkdir(mode=0o700)
        env = {key: value for key, value in os.environ.items()
               if key not in {"RUWAC_SOCKET", "RUWAC_STATE_FILE", "RUWAC_SESSION", "RUWAC_PANE"}}
        env.update(HOME=str(root), XDG_RUNTIME_DIR=str(runtime), XDG_STATE_HOME=str(state),
                   XDG_CONFIG_HOME=str(root / "config"))
        inside = dict(env, RUWAC_SOCKET=str(socket))

        def cli(*command, environment=env, check=True):
            return subprocess.run([binary, *command], env=environment, capture_output=True,
                                  text=True, timeout=15, check=check)

        def activate(*options, environment):
            reply = json.loads(cli(*options, "engine", "activate", "--json", environment=environment).stdout)
            result = reply["result"]
            assert reply["version"] == 0 and result["running"] is True and result["matches_installed"] is True
            assert result["machine"]["route_for_new_sessions"] == result["socket"]
            return result

        for options, environment, expected in (
            (("--socket", socket), inside, "omit --socket"),
            ((), dict(inside, RUWAC_STATE_FILE=str(root / "history.json")), "unset RUWAC_STATE_FILE"),
            (("--host", "fixture", "--socket", socket), env, "omit --socket"),
        ):
            refused = cli(*options, "engine", "activate", environment=environment, check=False)
            assert refused.returncode != 0 and expected in refused.stderr
        assert not list(socket.parent.glob("*.sock"))

        old = None
        try:
            if legacy:
                with (root / "old.log").open("w") as log:
                    old = subprocess.Popen([legacy, "--socket", socket, "serve"], env=env,
                                           stdout=log, stderr=subprocess.STDOUT)
                eventually(socket.is_socket, 10)
            else:
                assert activate(environment=inside)["socket"] == str(socket)

            with Client(socket) as client:
                session = client.call("session.create", {
                    "name": "retained work", "argv": ["/bin/sleep", "120"],
                })["session"]
                original = client.call("pane.list", {"session": session})
                assert len(original) == 1 and original[0]["pid"] > 0
                active = activate(environment=inside)["socket"]
                assert (active != str(socket)) == bool(legacy)

                shim = root / "ssh"
                record = root / "ssh.json"
                shim.write_text(
                    "#!/usr/bin/python3\nimport json, os, sys\nfrom pathlib import Path\n"
                    "Path(os.environ['SSH_FIXTURE_RECORD']).write_text(json.dumps(sys.argv[1:]))\n"
                    "os.execv('/bin/sh', ['sh', '-c', sys.argv[-1]])\n"
                )
                shim.chmod(0o700)
                remote = dict(env, PATH=str(root) + os.pathsep + env["PATH"],
                              SSH_FIXTURE_RECORD=str(record))
                observed = activate("--host", "fixture", "--remote-binary", binary, environment=remote)
                argv = json.loads(record.read_text())
                assert observed["socket"] == active and observed["start_requested"] is False
                assert "StrictHostKeyChecking=yes" in argv and "ForwardAgent=no" in argv
                assert old is None or old.poll() is None
                assert client.call("pane.list", {"session": session}) == original
        finally:
            for endpoint in socket.parent.glob("*.sock"):
                if endpoint != socket and not endpoint.name.startswith("engine-"):
                    continue
                try:
                    with Client(endpoint) as client:
                        client.call("daemon.stop")
                except (FileNotFoundError, ConnectionRefusedError):
                    pass
            if old is not None:
                try:
                    old.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    old.kill()
                    old.wait(timeout=5)
            eventually(lambda: not list(socket.parent.glob("*.sock")), 10)
    print("Verified local and SSH activation, scoped refusals and original PTY continuity.")


if __name__ == "__main__":
    main()
