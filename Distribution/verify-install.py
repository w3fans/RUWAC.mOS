#!/usr/bin/env python3
"""Qualify fresh and upgrade installs on a disposable macOS runner."""
import argparse
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import platform
import plistlib
import re
import stat
import subprocess
import sys
import unicodedata
import uuid
from zipfile import BadZipFile, ZipFile


DISTRIBUTION = Path(__file__).resolve().parent
BUNDLE = "RUWAC.app"
IDENTIFIER = "com.pzb.ruwac.mac"
PUBLISHED_SHA = "3f616d82ee2aa0c2b31f3c6cb2d072ad80af267d25ecd5c37a8df67523f62f17"
PUBLISHED_VERSION = "0.1.0"
PLIST = "Contents/Info.plist"
MAIN = "Contents/MacOS/RUWAC"
ENGINE = "Contents/Helpers/ruwac"
HELPERS = (ENGINE, "Contents/Helpers/ruwac-macos-files", "Contents/Helpers/ruwac-macos-rdp")
GITHUB = "https://github.com/w3fans/RUWAC.mOS"


def digest(stream):
    checksum = hashlib.sha256()
    for chunk in iter(lambda: stream.read(1024 * 1024), b""):
        checksum.update(chunk)
    return checksum.hexdigest()


def file_digest(path):
    with path.open("rb") as stream:
        return digest(stream)


def require(condition, message):
    if not condition:
        raise ValueError(message)


def inspect_archive(path, sha, version, executables):
    require(path.name == f"RUWAC-macOS-{version}.zip", "Unexpected archive filename.")
    with path.open("rb") as stream:
        require(digest(stream) == sha, f"Archive checksum mismatch for {path.name}.")
        with ZipFile(stream) as archive:
            entries = archive.infolist()
            require(sum(entry.file_size for entry in entries) <= 1024**3, "Archive exceeds 1 GiB unpacked.")
            paths = {}
            files = {}
            for entry in entries:
                name = entry.filename.rstrip("/")
                parts = name.split("/")
                require(entry.filename == entry.orig_filename and parts[0] in {BUNDLE, "__MACOSX"}
                        and not {".", "..", ""}.intersection(parts) and "\\" not in name
                        and not entry.filename.endswith("//"),
                        "Unexpected archive entry path.")
                key = unicodedata.normalize("NFC", name).casefold()
                require(key not in paths, "Duplicate or colliding archive paths.")
                paths[key] = (name, entry.is_dir())
                mode = stat.S_IFMT(entry.external_attr >> 16)
                require(mode != stat.S_IFLNK, "Unexpected archive symlink.")
                require(mode in (0, stat.S_IFDIR if entry.is_dir() else stat.S_IFREG),
                        "Unexpected archive entry type.")
                if parts[0] == BUNDLE and not entry.is_dir():
                    require(len(parts) > 1, "Expected the app as an archive directory.")
                    with archive.open(entry) as file:
                        files["/".join(parts[1:])] = digest(file)
            directories = {key: name for key, (name, is_dir) in paths.items() if is_dir}
            for name, _ in paths.values():
                for parent in PurePosixPath(name).parents:
                    spelling = parent.as_posix()
                    key = unicodedata.normalize("NFC", spelling).casefold()
                    require(key not in paths or paths[key][1],
                            "Archive file collides with a parent directory.")
                    require(directories.setdefault(key, spelling) == spelling,
                            "Colliding archive directory spellings.")
            for name in (PLIST, *executables):
                entry = archive.getinfo(f"{BUNDLE}/{name}")
                mode = entry.external_attr >> 16
                require(stat.S_ISREG(mode) and (name == PLIST or mode & 0o111),
                        f"Expected a regular bundle file with the appropriate mode: {name}.")
            plist_entry = archive.getinfo(f"{BUNDLE}/{PLIST}")
            require(plist_entry.file_size <= 1024 * 1024, "Oversized bundle plist.")
            info = plistlib.loads(archive.read(plist_entry))
    require(info["CFBundleIdentifier"] == IDENTIFIER and info["CFBundleExecutable"] == "RUWAC",
            "Unexpected bundle identity.")
    require(info["CFBundleShortVersionString"] == version, "Bundle version differs from archive version.")
    build = info["CFBundleVersion"]
    require(isinstance(build, str) and re.fullmatch(r"[1-9][0-9]*", build), "Expected a numeric Apple build.")
    return {"version": version, "build": int(build), "archive_sha256": sha, "bundle_files": files}


def check_installed_files(app, expected):
    actual = {}
    for path in app.rglob("*"):
        name = path.relative_to(app).as_posix()
        require(not path.is_symlink(), f"Unexpected installed symlink: {name}.")
        if path.is_dir():
            continue
        require(path.is_file(), f"Unexpected installed file type: {name}.")
        with path.open("rb") as stream:
            actual[name] = digest(stream)
    require(actual.keys() == expected.keys(), "Installed bundle file list differs from the archive.")
    for name, checksum in expected.items():
        require(actual[name] == checksum, f"Installed bytes differ for {name}.")


def native_version(port):
    """Return the numeric Apple bundle version for a macOS release identity."""
    match = re.fullmatch(r"((?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){2})(?:m[1-9][0-9]*)?", port)
    require(match, "Expected a Fedora version with an optional positive Mac revision.")
    return match.group(1)


def verify_release_ref(port, commit, version, build):
    def git(*args):
        return subprocess.run(["git", *args], cwd=DISTRIBUTION.parent, text=True,
                              capture_output=True, timeout=30)

    tag = f"v{port}"
    ref = f"refs/tags/{tag}"
    remote = git("ls-remote", "--tags", GITHUB + ".git", ref, ref + "^{}")
    require(remote.returncode == 0, "Could not check the public release tag.")
    refs = {name: target for target, name in (line.split("\t", 1) for line in remote.stdout.splitlines())}
    public_commit = refs.get(ref + "^{}", refs.get(ref))
    if public_commit is not None:
        require(public_commit == commit, f"Public release tag {tag} already points to {public_commit}.")
    local = git("rev-parse", "--verify", f"{ref}^{{commit}}")
    if local.returncode == 0:
        require(local.stdout.strip() == commit, f"Local release tag {tag} points to a different commit.")
    require(public_commit is not None or local.returncode == 0, f"Release tag {tag} is missing.")
    project = git("show", f"{commit}:project.yml")
    require(project.returncode == 0, "The tagged source commit is unavailable in this checkout.")
    settings = {"MARKETING_VERSION": version, "CURRENT_PROJECT_VERSION": str(build),
                "PRODUCT_BUNDLE_IDENTIFIER": IDENTIFIER}
    recorded_core = git("show", f"{commit}:engineering/upstream.json")
    require(recorded_core.returncode == 0 and
            json.loads(recorded_core.stdout)["product_version"] == port.split("m")[0],
            "Tagged source disagrees with the approved Fedora base.")
    if "m" in port:
        settings["RUWAC_PORT_REVISION"] = port.split("m")[1]
    for key, value in settings.items():
        pattern = rf"^ +{key}: +(?:\"{re.escape(value)}\"|{re.escape(value)}) *$"
        require(re.search(pattern, project.stdout, re.MULTILINE),
                f"Tagged source disagrees with the archive for {key}.")
    return {"tag": tag, "commit": commit, "public": public_commit is not None}


def rehearsal_architecture(run):
    architecture = platform.machine()
    require(architecture in ("arm64", "x86_64"), "Unsupported native Mac architecture.")
    if architecture == "x86_64":
        translated = run("/usr/bin/arch", "-x86_64", "/usr/sbin/sysctl", "-in", "sysctl.proc_translated")
        require(translated in ("", "0"), "Use a native Intel Mac for Intel install qualification.")
    return architecture


def check_installed_cli(app, expected_sha, port, architecture, run):
    helper = app / ENGINE
    observed_version = run("/usr/bin/arch", f"-{architecture}", helper, "--version")
    require(observed_version == f"RUWAC {port.split('m')[0]}",
            "The installed CLI reports a different Fedora product version.")
    observed_port = run("/usr/bin/arch", f"-{architecture}", helper, "--port-version")
    require(observed_port == port, "The installed CLI reports a different Mac port version.")
    require(file_digest(helper) == expected_sha, "Installed CLI bytes differ from the qualified archive.")
    return {"architecture": architecture, "version": observed_version,
            "port_version": observed_port, "sha256": expected_sha}


def check_signature_team(app, production, run):
    teams = set()
    for path in (app, *(app / name for name in HELPERS if production)):
        for arch in ("arm64", "x86_64"):
            run("/usr/bin/codesign", "--verify", "--strict", "--arch", arch, path)
            signature = run("/usr/bin/codesign", "-dv", "--verbose=4", "--arch", arch, path)
            require(re.search(r"^Authority=Developer ID Application:", signature, re.MULTILINE),
                    f"Expected Developer ID signing for {path.name} ({arch}).")
            team = re.search(r"^TeamIdentifier=([A-Z0-9]{10})$", signature, re.MULTILINE)
            require(team, f"Missing Developer ID team for {path.name} ({arch}).")
            if production:
                flags = re.search(r"^CodeDirectory .*flags=0x[0-9a-fA-F]+\(([^()\n]*)\)", signature, re.MULTILINE)
                require(flags and "runtime" in flags.group(1).split(","),
                        f"Expected hardened runtime for {path.name} ({arch}).")
            teams.add(team.group(1))
    require(len(teams) == 1, "Installed app and helpers use different Developer ID teams.")
    return teams.pop()


def qualify(brew, output, previous_zip, candidate_zip, version, previous, candidate, receipt, log):
    require(brew.is_file() and os.access(brew, os.X_OK), "Supply an existing Homebrew executable.")
    env = os.environ.copy()
    env.pop("HOMEBREW_CASK_OPTS", None)
    env.update(XDG_CONFIG_HOME=str(output / "config"), HOMEBREW_NO_AUTO_UPDATE="1", HOMEBREW_NO_INSTALL_CLEANUP="1",
               HOMEBREW_CACHE=str(output / "cache"), HOMEBREW_TEMP=str(output / "tmp"))
    (output / "tmp").mkdir()
    appdir = output / "Applications"
    appdir.mkdir()
    app = appdir / BUNDLE

    def run(*args):
        command = [str(arg) for arg in args]
        print(json.dumps(command), file=log, flush=True)
        result = subprocess.run(command, env=env, text=True, stdout=subprocess.PIPE,
                                stderr=subprocess.STDOUT, timeout=300, check=False)
        print(result.stdout, file=log, flush=True)
        require(result.returncode == 0, f"{command[0]} exited {result.returncode}. See install.log.")
        return result.stdout.strip()

    def installed():
        return "ruwac" in run(brew, "list", "--cask", "-1").splitlines()

    def render_cask(archive, port_version, sha):
        endpoint = f"{GITHUB}/releases/download/v{port_version}/{archive.name}"
        cask_source = run("/usr/bin/ruby", DISTRIBUTION / "render-cask.rb", port_version, sha, endpoint, GITHUB)
        cask_source = re.sub(r'^  url ".*"$', lambda _: f"  url {json.dumps(archive.as_uri())}",
                             cask_source, count=1, flags=re.MULTILINE)
        require(archive.as_uri() in cask_source, "Could not stage the rendered cask.")
        return cask_source + "\n"

    def check_app(expected, production):
        require(installed() and app.is_dir() and not app.is_symlink(), "The expected app was not installed.")
        executables = [MAIN, *HELPERS] if production else [MAIN]
        check_installed_files(app, expected["bundle_files"])
        run("/usr/bin/codesign", "--verify", "--deep", "--strict", app)
        for name in executables:
            path = app / name
            require(os.access(path, os.X_OK), f"Missing executable permissions: {name}.")
            slices = run("/usr/bin/lipo", "-archs", path).split()
            require(sorted(slices) == ["arm64", "x86_64"], f"Expected a universal binary: {name}.")
        team = check_signature_team(app, production, run)
        run("/usr/bin/xattr", "-p", "com.apple.quarantine", app)
        if production:
            run("/usr/bin/xcrun", "stapler", "validate", app)
        run("/usr/sbin/spctl", "--assess", "--type", "execute", app)
        status = {"result": "passed", "team": team, "build": expected["build"]}
        if production:
            status["hardened_runtime"] = True
            status["native_cli"] = check_installed_cli(app, expected["bundle_files"][ENGINE],
                                                       version, architecture, run)
        return status

    architecture = rehearsal_architecture(run)
    receipt["architecture"] = architecture
    receipt["macos"] = run("/usr/bin/sw_vers", "-productVersion")
    receipt["macos_build"] = run("/usr/bin/sw_vers", "-buildVersion")
    receipt["homebrew"] = run(brew, "--version")
    require(not installed(), "An existing RUWAC cask is installed. Use a disposable runner.")
    old_cask = render_cask(previous_zip, PUBLISHED_VERSION, previous["archive_sha256"])
    new_cask = render_cask(candidate_zip, version, candidate["archive_sha256"])
    # Exercise the normal named-cask resolution and trust path on Homebrew.
    tap = "ruwac-fixture/install-" + uuid.uuid4().hex
    target = tap + "/ruwac"
    origin = output / "tap-source"
    (origin / "Casks").mkdir(parents=True)
    (origin / "Casks/ruwac.rb").write_text(new_cask, encoding="utf-8")
    run("git", "init", "--quiet", origin)
    run("git", "-C", origin, "add", "Casks/ruwac.rb")
    run("git", "-C", origin, "-c", "user.name=Generated fixture", "-c", "user.email=fixture@localhost",
        "-c", "core.hooksPath=/dev/null", "-c", "commit.gpgSign=false", "commit", "-qm", "Generated cask")
    install_options = ("--cask", f"--appdir={appdir}")
    run(brew, "tap", tap, origin.as_uri())
    try:
        tapped = Path(run(brew, "--repository", tap)) / "Casks/ruwac.rb"
        require(tapped.read_text() == new_cask, "Tapped cask differs from the generated candidate.")
        run(brew, "install", *install_options, target)
        receipt["fresh_install"] = check_app(candidate, production=True)
        run(brew, "uninstall", "--cask", target)
        require(not installed() and not app.exists(), "Fresh installation was not removed.")
        tapped.write_text(old_cask, encoding="utf-8")
        run(brew, "install", *install_options, target)
        receipt["previous_install"] = check_app(previous, production=False)
        require(receipt["fresh_install"]["team"] == receipt["previous_install"]["team"],
                "The candidate changes the published app's Developer ID team.")
        tapped.write_text(new_cask, encoding="utf-8")
        run(brew, "upgrade", *install_options, target)
        receipt["upgrade"] = check_app(candidate, production=True)
        require(receipt["upgrade"]["team"] == receipt["previous_install"]["team"],
                "The upgraded app changes Developer ID team.")
        run(brew, "uninstall", "--cask", target)
        tapped.write_text(old_cask, encoding="utf-8")
        run(brew, "install", *install_options, target)
        receipt["rollback"] = check_app(previous, production=False)
    finally:
        if installed():
            run(brew, "uninstall", "--cask", target)
        run(brew, "untap", tap)
        require(not installed() and not app.exists(), "Homebrew install state remains after cleanup.")


def rehearsal_result_line(receipt):
    # The log digest itself is computed after writing this line.
    result = {key: value for key, value in receipt.items() if key != "install_log_sha256"}
    payload = json.dumps(result, sort_keys=True, separators=(",", ":"), allow_nan=False).encode("ascii")
    return "RUWAC_INSTALL_RESULT_SHA256 " + hashlib.sha256(payload).hexdigest()


def digest_install_transcript(stream, marker_offset):
    checksum = hashlib.sha256()
    stream.seek(0)
    remaining = marker_offset
    while remaining:
        chunk = stream.read(min(remaining, 1024 * 1024))
        require(chunk, "Install transcript ended before the final rehearsal result.")
        checksum.update(chunk)
        remaining -= len(chunk)
    return checksum.hexdigest()


def unique_receipt_fields(pairs):
    record = dict(pairs)
    require(len(record) == len(pairs), "Install receipt contains a duplicate JSON key.")
    return record


def compare_install_receipts(arm64, intel, commit, archive_sha):
    require(re.fullmatch(r"[a-f0-9]{40}", commit) and re.fullmatch(r"[a-f0-9]{64}", archive_sha),
            "Supply the approved commit and ZIP SHA-256.")
    expected_driver = file_digest(Path(__file__))
    records = []
    summary = {}
    teams = set()
    for path, architecture in ((arm64, "arm64"), (intel, "x86_64")):
        data = path.read_bytes()
        record = json.loads(data, object_pairs_hook=unique_receipt_fields)
        require(record["architecture"] == architecture and record["result"] == "passed" and
                record["mode"] == "homebrew", f"Expected a passing native {architecture} Homebrew rehearsal.")
        require(record["source_commit_from_signing_record"] == commit and record["release_ref"]["commit"] == commit,
                f"{architecture} source commit differs from the approved release.")
        require(record["verifier_sha256"] == expected_driver,
                f"{architecture} used a different install verifier.")
        result_line = ("\n" + rehearsal_result_line(record) + "\n").encode("ascii")
        with path.with_name("install.log").open("rb") as log:
            log_sha = digest(log)
            require(record["install_log_sha256"] == log_sha, f"{architecture} install log digest differs.")
            require(log.tell() >= len(result_line), f"{architecture} final rehearsal result differs from the log.")
            log.seek(-len(result_line), os.SEEK_END)
            # The leading newline anchors the marker to its own line. It belongs to the transcript.
            transcript_end = log.tell() + 1
            require(log.read() == result_line, f"{architecture} final rehearsal result differs from the log.")
            require(record.get("install_transcript_sha256") == digest_install_transcript(log, transcript_end),
                    f"{architecture} install transcript digest differs from the final rehearsal result.")
        candidate, previous = record["candidate_archive"], record["previous_archive"]
        port = record["port_version"]
        require(candidate["archive_sha256"] == archive_sha and previous["archive_sha256"] == PUBLISHED_SHA,
                f"{architecture} archive digests differ from the approved ZIPs.")
        require(record["release_ref"]["tag"] == f"v{port}" and candidate["version"] == native_version(port) and
                previous["version"] == PUBLISHED_VERSION and
                candidate["build"] > record["previous_release_build"] >= previous["build"],
                f"{architecture} release identity differs from the approved build.")
        for stage, archive in (("fresh_install", candidate), ("previous_install", previous),
                               ("upgrade", candidate), ("rollback", previous)):
            outcome = record[stage]
            require(outcome["result"] == "passed" and outcome["build"] == archive["build"],
                    f"{architecture} {stage} did not verify the expected build.")
            teams.add(outcome["team"])
        require({PLIST, MAIN, *HELPERS} <= candidate["bundle_files"].keys() and
                {PLIST, MAIN} <= previous["bundle_files"].keys(), f"{architecture} bundle manifests are incomplete.")
        require(all(record[stage].get("hardened_runtime") is True for stage in ("fresh_install", "upgrade")),
                f"{architecture} installed hardened runtime evidence is missing.")
        expected_cli = {"architecture": architecture, "version": f"RUWAC {port.split('m')[0]}",
                        "port_version": port, "sha256": candidate["bundle_files"][ENGINE]}
        require(all(record[stage]["native_cli"] == expected_cli for stage in ("fresh_install", "upgrade")),
                f"{architecture} installed CLI evidence differs from the approved ZIP.")
        require(record["macos"] and record["macos_build"], f"{architecture} macOS identity is missing.")
        summary[architecture] = {"macos": record["macos"], "macos_build": record["macos_build"],
                                 "receipt_sha256": hashlib.sha256(data).hexdigest(), "install_log_sha256": log_sha}
        records.append(record)

    require(all(records[0][field] == records[1][field] for field in
                ("candidate_archive", "previous_archive", "port_version", "previous_release_build")),
            "Native rehearsals disagree on the archive manifest or release identity.")
    require(len(teams) == 1 and re.fullmatch(r"[A-Z0-9]{10}", next(iter(teams))),
            "Native rehearsals disagree on the Developer ID team.")
    return {"result": "passed", "source_commit": commit, "candidate_sha256": archive_sha,
            "port_version": records[0]["port_version"], "verifier_sha256": expected_driver,
            "native_receipts": summary}


def compare_main(argv):
    parser = argparse.ArgumentParser(description="Compare native Homebrew receipts for one approved signed archive.")
    parser.add_argument("--arm64", type=Path, required=True, help="Apple silicon receipt.json")
    parser.add_argument("--intel", type=Path, required=True, help="Intel receipt.json")
    parser.add_argument("--source-commit", required=True, help="Commit from the candidate signing record")
    parser.add_argument("--candidate-sha256", required=True)
    args = parser.parse_args(argv)
    try:
        summary = compare_install_receipts(args.arm64, args.intel, args.source_commit, args.candidate_sha256)
    except (KeyError, OSError, TypeError, ValueError) as error:
        print(error, file=sys.stderr)
        return 1
    print(json.dumps(summary, indent=2))
    return 0


def main():
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--candidate", type=Path, required=True)
    parser.add_argument("--candidate-sha256", required=True)
    parser.add_argument("--port-version", required=True)
    parser.add_argument("--source-commit", required=True, help="Commit from the candidate signing record")
    parser.add_argument("--previous", type=Path, required=True, help="Published v0.1.0 ZIP")
    parser.add_argument("--output", type=Path, required=True, help="New evidence directory")
    parser.add_argument("--check-release-ref", action="store_true", help="Check Git release identity in archive mode")
    parser.add_argument("--previous-release-build", type=int, help="Previous Apple build from the approved allocation")
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--brew", type=Path, help="Existing Homebrew executable on a disposable Mac")
    mode.add_argument("--metadata-only", action="store_true", help="Read the archive files without installing")
    args = parser.parse_args()
    try:
        candidate_version = native_version(args.port_version)
    except ValueError as error:
        parser.error(str(error))
    if not re.fullmatch(r"[a-f0-9]{64}", args.candidate_sha256):
        parser.error("Supply a lowercase SHA-256.")
    if not re.fullmatch(r"[a-f0-9]{40}", args.source_commit):
        parser.error("Supply the full source commit from the candidate signing record.")
    output = args.output.resolve()
    output.mkdir()
    receipt = {"date": datetime.now(timezone.utc).isoformat(), "source_commit_from_signing_record": args.source_commit,
               "port_version": args.port_version, "mode": "archives" if args.metadata_only else "homebrew",
               "verifier_sha256": file_digest(Path(__file__)), "result": "failed"}
    try:
        candidate_zip, previous_zip = args.candidate.resolve(strict=True), args.previous.resolve(strict=True)
        previous = inspect_archive(previous_zip, PUBLISHED_SHA, PUBLISHED_VERSION, (MAIN,))
        receipt["previous_archive"] = previous
        candidate = inspect_archive(candidate_zip, args.candidate_sha256, candidate_version, (MAIN, *HELPERS))
        receipt["candidate_archive"] = candidate
        require(tuple(map(int, candidate_version.split("."))) > (0, 1, 0), "Apple version must increase.")
        require(candidate["build"] > previous["build"], "Apple build must increase.")
        if args.brew:
            require(platform.system() == "Darwin", "Homebrew qualification requires macOS.")
        if args.brew or args.check_release_ref:
            previous_build = args.previous_release_build
            require(previous_build is not None and previous_build >= previous["build"],
                    "Supply the previous Apple build from the approved allocation.")
            receipt["previous_release_build"] = previous_build
            require(candidate["build"] > previous_build, "Apple build must exceed the previous release build.")
            receipt["release_ref"] = verify_release_ref(args.port_version, args.source_commit,
                                                        candidate_version, candidate["build"])
        if args.brew:
            install_log = output / "install.log"
            with install_log.open("w", encoding="utf-8") as log:
                qualify(args.brew.absolute(), output, previous_zip, candidate_zip, args.port_version,
                        previous, candidate, receipt, log)
                log.flush()
                receipt["install_transcript_sha256"] = file_digest(install_log)
                receipt["result"] = "passed"
                print(rehearsal_result_line(receipt), file=log)
            receipt["install_log_sha256"] = file_digest(install_log)
        else:
            receipt["result"] = "passed"
    except (BadZipFile, KeyError, OSError, ValueError, subprocess.SubprocessError) as error:
        receipt["result"] = "failed"
        receipt["error"] = str(error)
        print(error, file=sys.stderr)
    finally:
        (output / "receipt.json").write_text(json.dumps(receipt, indent=2) + "\n", encoding="utf-8")
    return int(receipt["result"] != "passed")


if __name__ == "__main__":
    if sys.argv[1:2] == ["compare-receipts"]:
        raise SystemExit(compare_main(sys.argv[2:]))
    raise SystemExit(main())
