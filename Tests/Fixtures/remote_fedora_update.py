#!/usr/bin/env python3
"""Verify the packaged CLI's explicit SSH package-update contract."""
import argparse
import json
import os
from pathlib import Path
import shlex
import subprocess
import sys
import tempfile


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    binary = parser.parse_args().binary.resolve()
    with tempfile.TemporaryDirectory(prefix="rwupdate-") as directory:
        root = Path(directory)
        calls = root / "ssh.jsonl"
        ssh = root / "ssh"
        ssh.write_text(f"#!{sys.executable}\n" + """\
import json
import os
from pathlib import Path
import shlex
import sys

arguments = sys.argv[1:]
with Path(os.environ["RUWAC_FIXTURE_SSH_LOG"]).open("a") as log:
    print(json.dumps(arguments), file=log)
words = shlex.split(arguments[-1])
if words[1:] == ["update", "status", "--json"]:
    print(os.environ["RUWAC_FIXTURE_SSH_STATUS"])
elif words[1:] == ["update", "apply"]:
    sys.exit(int(os.environ["RUWAC_FIXTURE_SSH_EXIT"]))
else:
    sys.exit(2)
""")
        ssh.chmod(0o700)
        env = dict(os.environ, PATH=str(root) + os.pathsep + os.environ["PATH"],
                   RUWAC_FIXTURE_SSH_LOG=str(calls))
        target = ["--host", "fixture", "--remote-binary", "/usr/local/ruwac's helper"]

        def launch(*args, state=None, code=0):
            calls.write_text("")
            process = subprocess.run(
                [binary, *args], capture_output=True, text=True, timeout=15,
                env=dict(env, RUWAC_FIXTURE_SSH_STATUS=json.dumps(state),
                         RUWAC_FIXTURE_SSH_EXIT=str(code)),
            )
            requests = [json.loads(line) for line in calls.read_text().splitlines()]
            for request in requests:
                assert request[-3:-1] == ["--", "fixture"]
                assert all(option in request for option in
                           ("StrictHostKeyChecking=yes", "ForwardAgent=no", "ClearAllForwardings=yes"))
                assert shlex.split(request[-1])[0] == target[-1]
            return process, [(request[0], shlex.split(request[-1])[1:]) for request in requests]

        status = {"version": 0, "result": {"automatic": False, "manual_apply": True,
                                           "installed_rpm": "0.6.5-1.fc44.x86_64"}}
        observe = ("-T", ["update", "status", "--json"])
        transact = ("-tt", ["update", "apply"])
        result, requests = launch(*target, "update", "status", "--json", state=status)
        assert result.returncode == 0 and json.loads(result.stdout) == status and requests == [observe]
        result, requests = launch(*target, "update", "apply", state=status)
        assert result.returncode == 0 and requests == [observe, transact]
        result, requests = launch(*target, "update", "apply", state=status, code=1)
        assert result.returncode != 0 and "did not complete" in result.stderr and requests == [observe, transact]

        for field in (False, None, "true"):
            report = {"version": 0, "result": {"automatic": False, "manual_apply": field}}
            result, requests = launch(*target, "update", "apply", state=report)
            assert result.returncode != 0 and "does not support" in result.stderr and requests == [observe]
        for report in ({"version": 1, "result": status["result"]},
                       {"version": 0, "error": {"code": "denied"}, "result": status["result"]},
                       {"version": 0, "result": {"manual_apply": True}}):
            result, requests = launch(*target, "update", "apply", state=report)
            assert result.returncode != 0 and "status rejected" in result.stderr and requests == [observe]
        for args, diagnostic in (
            ([*target, "--socket", str(root / "fixture.sock"), "update", "apply"], "omit --socket"),
            ([*target, "update", "apply", "--graphical"], "remote package update:"),
            (["update", "apply"], "Homebrew"),
        ):
            result, requests = launch(*args)
            assert result.returncode != 0 and diagnostic in result.stderr and not requests
    print("Verified remote read-only status, capability gating, PTY-bound apply and failure propagation.")


if __name__ == "__main__":
    main()
