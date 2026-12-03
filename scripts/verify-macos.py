#!/usr/bin/env python3
"""Build and verify one committed Mac source snapshot and emit artifact receipts."""
import argparse
from collections import deque
from contextlib import contextmanager, ExitStack
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import platform
import plistlib
import re
import shutil
import subprocess
import sys
import tempfile
import time

from xctest_crash import find_reports

ROOT = Path(__file__).resolve().parents[1]


def read(*command, cwd=ROOT):
    return subprocess.check_output(command, cwd=cwd, text=True).strip()


def hash_file(path):
    with path.open("rb") as stream:
        result = hashlib.sha256()
        for data in iter(lambda: stream.read(1024 * 1024), b""):
            result.update(data)
    return result.hexdigest()


def resource_digests(directory):
    if directory.is_symlink() or not directory.is_dir():
        raise ValueError("Missing or linked application resources directory.")
    hashes = {}
    for item in sorted(directory.rglob("*")):
        if item.is_symlink() or not (item.is_dir() or item.is_file()):
            raise ValueError("Unexpected application resource type.")
        if item.is_file():
            hashes[item.relative_to(directory).as_posix()] = hash_file(item)
    if not hashes:
        raise ValueError("Missing application resource files.")
    return hashes


def verify_app_resources(source, *apps):
    expected = resource_digests(source / "App/Resources")
    for app in apps:
        if resource_digests(app / "Contents/Resources/Resources") != expected:
            raise RuntimeError("Bundled resources differ from committed application resources.")
    return expected


def native_toolchain():
    observed = {
        "macos_build": read("/usr/bin/sw_vers", "-buildVersion"),
        "xcode": read("xcodebuild", "-version"),
        "rust": read("rustc", "--version"),
    }
    if not all(observed.values()):
        raise RuntimeError("The native toolchain did not report its build identity.")
    return observed


def verify_replay_environment(path, observed):
    raw = path.read_bytes()
    observed["reference_native_receipt_sha256"] = hashlib.sha256(raw).hexdigest()
    reference = json.loads(raw)
    if not isinstance(reference, dict) or reference.get("schema") != 1:
        raise ValueError("The reference native receipt has an unsupported schema.")
    fields = ("source_commit", "source_tree", "source_archive_sha256", "driver_sha256",
              "executed_architecture", "macos_build", "xcode", "rust")
    for field in fields:
        if field not in reference or reference[field] != observed[field]:
            raise RuntimeError(f"The native replay environment differs for {field}.")


def verification_driver(source):
    digests = {}
    for filename in ("scripts/verify-macos.py", "scripts/xctest_crash.py"):
        digest = hash_file(source / filename)
        if hash_file(ROOT / filename) != digest:
            raise RuntimeError("Verification driver differs from the selected commit.")
        digests[filename] = digest
    return digests


def test_results(result_bundle, section="summary"):
    command = ["xcrun", "xcresulttool", "get", "test-results", section, "--path", str(result_bundle)]
    return json.loads(subprocess.check_output(command, text=True, timeout=30))


def required_app_tests(args):
    names = [
        "FileTransferPickerTests/configuresNativePanelsForEachDirection",
        "FileTransferPickerTests/cancelsTheOwningWindowsNativeOpenSheet",
        "FileTransferPickerTests/reportsAnUnavailableSystemOpenPanel",
        "FileTransferPickerTests/cancelsTheOwningWindowsNativeSaveSheet",
        "FileTransferPickerTests/revealsOnlyVerifiedLocalDownloads",
        "WorkspaceInventoryTests/opensSavedLayoutWithTheSameAuthenticatedRDPAndFilesViews",
        "WorkspaceInventoryTests/startsDynamicRemoteDesktopAtItsAllocatedViewport",
        "SSHKeyAuthorizationTests/authorizesOnlyTheReviewedKeyThroughRealOpenSSH",
        "DraftImageTests/attachesToLocalSSHAndNestedDraftsThroughTheGuardedRoutes",
        "PreviewTunnelTests/cancelledAttemptLeavesTheReplacementLoopbackTunnelUsable",
        "PrimaryRelayTests/deliversOnlyTheConfirmedMousePairToTheAuthenticatedRDPServer",
        "WorkspaceInventoryTests/reparentsAnAttachedTerminalWithoutRestartingItsProcess",
        "WorkspaceInventoryTests/movesASizingControllerWithoutChangingItsAttachedClient",
        "TerminalAccessibilityTests/exposesVisibleTerminalLinesAndWideCharactersForReading",
        "TerminalAccessibilityTests/omitsScrolledOffHistoryFromTheLiveAccessibilityValue",
        "RDPCanvasTests/exposesOnlyTheConnectedFrameInTheNativeAccessibilityTree",
        "RDPCanvasTests/renegotiatesScalingAtTheSameNativeViewportSize",
        "TerminalLinksTests/opensPlainAndExplicitDocumentLinksFromALiveLocalTerminal",
    ]
    if args.older_engine:
        names.append("WorkspaceInventoryTests/routesNewMacTerminalsAroundALiveOlderEngineAndRestoresTheExactSocket")
    if args.previous_engine:
        names.append("WorkspaceInventoryTests/givesNewTerminalsTheUpdatedMacRevisionWhilePreservingExistingWork")
    if args.fedora_secret_service:
        names.append("RemminaCredentialImportTests/retrievesTheReviewedCredentialFromFedoraSecretService")
    if args.fedora_gnome_rdp:
        names.append("WorkspaceInventoryTests/movesLiveFedoraGNOMEDesktopAndReceivesAnotherFrame")
    return names


def matching_test_results(report, names):
    matches = {name: [] for name in names}

    def walk(nodes):
        for node in nodes:
            if node.get("nodeType") == "Test Case":
                identifier = node.get("nodeIdentifier", "")
                name = identifier.removeprefix("RUWACMacTests/").removesuffix("()")
                if name in matches:
                    matches[name].append({"identifier": identifier, "result": node.get("result")})
            walk(node.get("children", ()))

    walk(report["testNodes"])
    return matches


def require_passing_tests(matches):
    for name, records in matches.items():
        if len(records) != 1 or records[0]["result"] != "Passed":
            raise RuntimeError(f"Expected one passing Xcode result for required fixture: {name}.")
    return {name: records[0] for name, records in matches.items()}


def record_app_test_results(result_bundle, checkpoint, *, show_failures=False):
    summary = test_results(result_bundle)
    if show_failures:
        for failure in summary.get("testFailures", []):
            print("XCTest issue: " + json.dumps(failure), flush=True)
    checkpoint["app_tests"] = {
        field: summary[field] for field in ("passedTests", "failedTests", "skippedTests")
    }
    checkpoint["required_app_test_observations"] = matching_test_results(
        test_results(result_bundle, "tests"), checkpoint["required_app_tests"],
    )


def write_receipt(output, receipt, *, replay_reference=None):
    if replay_reference is not None:
        receipt = {**receipt, "reference_native_receipt_sha256": replay_reference}
    pending = output / ".receipt.json.tmp"
    pending.write_text(json.dumps(receipt, indent=2) + "\n")
    pending.replace(output / "receipt.json")


def print_xctest_crashes(results, output, started):
    app = output / "debug/Build/Products/Debug/RUWAC.app"
    executable = app / "Contents/MacOS/RUWAC"
    binaries = [executable, app / "Contents/MacOS/RUWAC.debug.dylib",
                app / "Contents/PlugIns/RUWACMacTests.xctest/Contents/MacOS/RUWACMacTests"]
    image_uuids = {}
    for binary in binaries:
        if binary.is_file():
            symbols = subprocess.run(["xcrun", "dwarfdump", "--uuid", str(binary)],
                                     capture_output=True, text=True, check=True, timeout=10).stdout
            image_uuids[binary.name] = {uuid.lower() for uuid in re.findall(r"UUID: ([0-9a-f-]{36})", symbols, re.I)}
    if not image_uuids.get(executable.name):
        print("Native crash summary unavailable: missing test executable.", flush=True)
        return

    crash_root = Path.home() / "Library" / "Logs" / "DiagnosticReports"
    reports = [*crash_root.glob("RUWAC-*.ips"), *(crash_root / "Retired").glob("RUWAC-*.ips")]
    if results.is_dir():
        diagnostics = output / "xcresult-diagnostics"
        try:
            subprocess.run(["xcrun", "xcresulttool", "export", "diagnostics", "--path", str(results),
                            "--output-path", str(diagnostics)],
                           capture_output=True, check=True, timeout=30)
        except (OSError, subprocess.SubprocessError):
            pass
        reports.extend(diagnostics.rglob("*.ips"))

    matched = find_reports(reports, executable, image_uuids, started)
    if not matched:
        print("Native crash summary unavailable: no fresh report matched the test binary.", flush=True)
        return
    for record in matched:
        print("Native crash stack: " + json.dumps(record), flush=True)


def xcode_command(output, helpers, swift_packages):
    return ["xcodebuild", "-project", "RUWACMac.xcodeproj", "-scheme", "RUWACMac",
            "-clonedSourcePackagesDirPath", str(swift_packages or output / "swift-packages"),
            "-disablePackageRepositoryCache",
            "-onlyUsePackageVersionsFromResolvedFile", "-disableAutomaticPackageResolution",
            f"RUWAC_NATIVE_HELPERS_DIR={helpers}"]


def verify(args, checkpoint):
    os.umask(0o077)
    compatibility = {name: path for name, path in (("older-engine", args.older_engine),
                                                   ("previous-engine", args.previous_engine)) if path is not None}
    compatibility_hashes = {name: hash_file(path) for name, path in compatibility.items()}
    output = args.output.resolve()
    if output.is_relative_to(ROOT):
        raise ValueError("Use a fresh evidence directory outside the source checkout.")
    output.mkdir(mode=0o700, parents=True, exist_ok=False)
    source = output / "source"
    source.mkdir()
    commit, tree = read("git", "show", "-s", "--format=%H %T", "HEAD").split()
    arch = platform.machine()
    completed = []
    checkpoint.update(schema=1, status="incomplete", source_commit=commit, source_tree=tree,
                      executed_architecture=arch, macos=platform.mac_ver()[0],
                      requested_architecture=args.expect_arch, active_check="setup", checks=completed,
                      created_utc=datetime.now(timezone.utc).isoformat())
    required_tests = required_app_tests(args)
    checkpoint["required_app_tests"] = required_tests
    write_receipt(output, checkpoint)
    snapshot = output / "source.tar"
    with snapshot.open("wb") as stream:
        subprocess.run(["git", "archive", commit], cwd=ROOT, stdout=stream, check=True)
    checkpoint["source_archive_sha256"] = hash_file(snapshot)
    subprocess.run(["/usr/bin/tar", "-xf", snapshot, "-C", source], check=True)

    checkpoint["driver_sha256"] = verification_driver(source)
    write_receipt(output, checkpoint)

    rust_host = next(line.split(": ", 1)[1] for line in read("rustc", "-vV").splitlines() if line.startswith("host: "))
    if (arch, rust_host) not in {("arm64", "aarch64-apple-darwin"), ("x86_64", "x86_64-apple-darwin")}:
        raise ValueError("The Rust compiler must target the executing Mac architecture.")
    if args.expect_arch and args.expect_arch != arch:
        raise ValueError("This job is running on the wrong architecture.")
    translated = subprocess.run(["sysctl", "-in", "sysctl.proc_translated"], capture_output=True, text=True)
    if translated.stdout.strip() == "1":
        raise ValueError("Run verification using a native shell, outside Rosetta.")

    toolchain = native_toolchain()
    checkpoint.update(toolchain)
    if args.replay_environment:
        verify_replay_environment(args.replay_environment, checkpoint)
    write_receipt(output, checkpoint)

    # The standard macOS user temp path can exceed sockaddr_un.sun_path.
    env = {**os.environ, "MACOSX_DEPLOYMENT_TARGET": "14.0", "PYTHONDONTWRITEBYTECODE": "1",
           "TMPDIR": "/private/tmp", "RUWAC_TEST_PYTHON": sys.executable}
    env.setdefault("CARGO_TARGET_DIR", str(output / "rust-target"))
    if not Path(env["CARGO_TARGET_DIR"]).is_absolute():
        raise ValueError("CARGO_TARGET_DIR must be absolute.")
    logs = []

    def run(name, command, *, environment=env, timeout=900, cwd=source):
        log = output / (name + ".log")
        checkpoint["active_check"] = name
        write_receipt(output, checkpoint)
        print(f"Running {name}", flush=True)
        started = time.monotonic()
        with log.open("wb") as stream:
            result = subprocess.run(command, cwd=cwd, env=environment, stdout=stream,
                                    stderr=subprocess.STDOUT, timeout=timeout)
        if result.returncode:
            checkpoint["exit_status"] = result.returncode
            if args.show_failures:
                print(f"Last lines of {log.name}:", flush=True)
                with log.open(encoding="utf-8", errors="replace") as stream:
                    print("".join(deque(stream, maxlen=100)), flush=True)
            raise RuntimeError(f"{name} failed with exit status {result.returncode}. See {log.name}.")
        completed.append({"check": name, "seconds": round(time.monotonic() - started, 3)})
        checkpoint["active_check"] = None
        write_receipt(output, checkpoint)
        logs.append(log)
        return log

    def python(name, target, *options, environment=env):
        return run(name, [sys.executable, "-B", str(source / target), *map(str, options)], environment=environment)

    python("inventory", "scripts/public-files.py", "--check")
    python("privacy-tests", "scripts/test-privacy-check.py")
    python("native-result-fixture", "scripts/test-native-results.py")
    python("xctest-crash-privacy", "scripts/test-xctest-crash.py")
    # Use the initialized verifier interpreter for time-sensitive PTY children.
    run("fixture-python", [sys.executable, "-B", "-c", "import os, signal; assert callable(os.fork)"])

    dependency_log = run("headless-dependencies", ["cargo", "tree", "--locked", "-e", "normal", "-p", "ruwac-cli",
                                                   "--manifest-path", "NativeEngine/Cargo.toml"])
    if re.search(r"\b(?:ironrdp\S*|gtk4?\S*|swiftterm|vte4)\s+v[0-9]", dependency_log.read_text(), re.I):
        raise RuntimeError("Native desktop dependency entered the headless engine graph.")

    for group, manifest in (("engine", "NativeEngine/Cargo.toml"), ("files", "NativeFiles/Cargo.toml"),
                            ("rdp", "NativeRDP/Cargo.toml")):
        command = ["cargo", "test", "--locked", "--manifest-path", manifest]
        if group == "engine":
            command.append("--workspace")
        if args.lint:
            lint = ["cargo", "clippy", "--locked", "--all-targets", "--manifest-path", manifest]
            if group == "engine":
                lint.append("--workspace")
            run(group + "-lint", lint, timeout=1800)
        run(group + "-tests", command, timeout=1800)
    recovery_log = run("files-test-executable", ["cargo", "test", "--locked", "--no-run", "--message-format=json",
                                                 "--manifest-path", "NativeFiles/Cargo.toml"])
    executables = []
    for row in recovery_log.read_text().splitlines():
        if row.startswith("{"):
            data = json.loads(row)
            if data.get("reason") == "compiler-artifact" and data.get("profile", {}).get("test") and data.get("executable"):
                executables.append(data["executable"])
    if len(executables) != 1:
        raise RuntimeError("Expected exactly one Files recovery test executable.")

    helpers = output / "helpers"
    mode = "--universal" if args.universal else "--native"
    run("helpers", ["bash", "Distribution/build-native-helpers.sh", str(helpers), mode], timeout=2400)
    fixture_log = run("rdp-peer", ["bash", "NativeRDP/tests/build-loopback-fixture.sh", str(output)], timeout=1800)
    rdp_peer = Path(fixture_log.read_text().splitlines()[-1])
    if not rdp_peer.is_file() or not rdp_peer.is_relative_to(output):
        raise RuntimeError("Invalid RDP fixture executable.")

    run("project", ["xcodegen", "generate"])
    swiftpm = source / "RUWACMac.xcodeproj/project.xcworkspace/xcshareddata/swiftpm"
    swiftpm.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(source / "Package.resolved", swiftpm / "Package.resolved")
    xcode = xcode_command(output, helpers, args.swift_packages)

    with tempfile.TemporaryDirectory(prefix="rwci-", dir="/private/tmp") as local:
        config = Path(local)
        results = output / "app.xcresult"
        with ExitStack() as resources:
            rdp = config / "rdp"
            rdp.mkdir()
            with (rdp / "cert.cnf").open("w") as stream:
                stream.write("[req]\ndistinguished_name=dn\nx509_extensions=test\nprompt=no\n"
                             "[dn]\nCN=RUWAC fixture\n[test]\nbasicConstraints=critical,CA:false\n"
                             "subjectAltName=IP:127.0.0.1\nkeyUsage=digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\n")
            run("fixture-certificate", ["openssl", "req", "-x509", "-newkey", "rsa:2048", "-sha256", "-nodes",
                                        "-days", "1", "-config", str(rdp / "cert.cnf"), "-keyout", str(rdp / "key.pem"),
                                        "-out", str(rdp / "cert.pem")])
            resources.enter_context(peer([str(rdp_peer), str(rdp)], rdp / "server-ready.json",
                                          output / "rdp-app-fixture.log", {**env, "RUWAC_FIXTURE_FRAME_MARKERS": "1"}))
            dynamic_rdp = config / "dynamic-rdp"
            dynamic_rdp.mkdir()
            for name in ("cert.pem", "key.pem"):
                shutil.copyfile(rdp / name, dynamic_rdp / name)
            dynamic_ready = dynamic_rdp / "server-ready.json"
            resources.enter_context(peer([str(rdp_peer), str(dynamic_rdp)], dynamic_ready,
                                          output / "rdp-dynamic-fixture.log",
                                          {**env, "RUWAC_FIXTURE_HONOR_CLIENT_SIZE": "1"}))
            ssh = config / "ssh"
            keys = config / "keys"
            ssh.mkdir()
            keys.mkdir()
            resources.enter_context(peer([sys.executable, "-B", str(source / "Tests/Fixtures/workspace-endpoints.py"),
                                          str(ssh), str(rdp)], ssh / "ready", output / "ssh-app-fixture.log", env,
                                         startup_timeout=30, startup_phases=(
                                             "preview-http-bind", "ssh-key-generation", "profile-preparation",
                                             "rdp-certificate", "sshd-listener", "ssh-authentication",
                                             "sshd-bind-conflict", "profile-publication",
                                         )))
            resources.enter_context(peer([sys.executable, "-B", str(source / "Tests/ssh-key-authorization-fixture.py"),
                                          str(keys)], keys / "ready", output / "key-fixture.log", env))
            transfer_state = config / "transfer-state"
            transfer_state.mkdir()
            test_env = {**env, "TEST_RUNNER_XDG_STATE_HOME": str(transfer_state),
                        "TEST_RUNNER_RUWAC_WINDOW_FIXTURE_PLIST": str(ssh / "preferences.plist"),
                        "TEST_RUNNER_RUWAC_WINDOW_FIXTURE_ACCEPTED": str(rdp / "accepted-marker-0.json"),
                        "TEST_RUNNER_RUWAC_DYNAMIC_RDP_FIXTURE": str(dynamic_ready),
                        "TEST_RUNNER_RUWAC_KEY_AUTHORIZATION_FIXTURE": str(keys),
                        "TEST_RUNNER_RUWAC_SSH_JUMP_FIXTURE": "1", "TEST_RUNNER_RUWAC_REMMINA_CREDENTIAL_FIXTURE": "1"}
            if developer_dir := env.get("DEVELOPER_DIR"):
                test_env["TEST_RUNNER_RUWAC_FIXTURE_DEVELOPER_DIR"] = developer_dir
            if args.older_engine:
                test_env["TEST_RUNNER_RUWAC_OLDER_ENGINE"] = str(args.older_engine)
            if args.previous_engine:
                test_env["TEST_RUNNER_RUWAC_PREVIOUS_PORT_ENGINE"] = str(args.previous_engine)
            if args.fedora_secret_service:
                if not args.fedora_secret_service.is_file():
                    raise ValueError("The private Fedora Secret Service fixture descriptor is missing.")
                test_env["TEST_RUNNER_RUWAC_FEDORA_SECRET_SERVICE_FIXTURE"] = str(args.fedora_secret_service)
            if args.fedora_gnome_rdp:
                if not args.fedora_gnome_rdp.is_file():
                    raise ValueError("The private Fedora GNOME RDP fixture descriptor is missing.")
                test_env["TEST_RUNNER_RUWAC_FEDORA_GNOME_RDP_FIXTURE"] = str(args.fedora_gnome_rdp)
            test_started = time.time()
            try:
                run("app-tests", xcode + [
                    "test", "-destination", f"platform=macOS,arch={arch}", "-derivedDataPath", str(output / "debug"),
                    "-resultBundlePath", str(results), f"ARCHS={arch}", "ONLY_ACTIVE_ARCH=YES",
                    "PRODUCT_BUNDLE_IDENTIFIER=com.pzb.ruwac.mac.verify",
                ], environment=test_env, timeout=1800)
            except (RuntimeError, subprocess.TimeoutExpired):
                if results.is_dir():
                    try:
                        record_app_test_results(results, checkpoint, show_failures=args.show_failures)
                    except (KeyError, OSError, ValueError, subprocess.SubprocessError) as error:
                        checkpoint["app_test_report_failure"] = type(error).__name__
                if args.show_failures:
                    try:
                        print_xctest_crashes(results, output, test_started)
                    except (OSError, ValueError, subprocess.SubprocessError):
                        print("Native crash summary unavailable.", flush=True)
                raise
    checkpoint["active_check"] = "app-test-results"
    write_receipt(output, checkpoint)
    started = time.monotonic()
    record_app_test_results(results, checkpoint)
    required_results = require_passing_tests(checkpoint["required_app_test_observations"])
    app_tests = checkpoint["app_tests"]
    if not app_tests["passedTests"] or app_tests["failedTests"]:
        raise RuntimeError("Xcode recorded failed or missing application tests.")
    checkpoint["required_app_test_results"] = required_results
    completed.append({"check": "app-test-results", "seconds": round(time.monotonic() - started, 3)})
    checkpoint["active_check"] = None
    write_receipt(output, checkpoint)
    tested_app = output / "debug/Build/Products/Debug/RUWAC.app"
    native_paths = [Path("Contents/MacOS/RUWAC"),
                    *(Path("Contents/Helpers") / name for name in ("ruwac", "ruwac-macos-files", "ruwac-macos-rdp"))]
    tested_binaries = [tested_app / name for name in native_paths]
    tested_binaries.append(tested_app / "Contents/PlugIns/RUWACMacTests.xctest/Contents/MacOS/RUWACMacTests")
    debug_library = tested_app / "Contents/MacOS/RUWAC.debug.dylib"
    if debug_library.is_file():
        tested_binaries.append(debug_library)
    debug_hashes = {str(binary.relative_to(tested_app)): hash_file(binary) for binary in tested_binaries}

    arches = ["arm64", "x86_64"] if args.universal else [arch]
    run("archive-build", xcode + ["build", "-configuration", "Release",
        "-destination", "generic/platform=macOS", "-derivedDataPath", str(output / "release"),
        "ARCHS=" + " ".join(arches), "ONLY_ACTIVE_ARCH=NO",
        "PRODUCT_BUNDLE_IDENTIFIER=com.pzb.ruwac.mac.verify"], timeout=1800)
    app = output / "release/Build/Products/Release/RUWAC.app"
    binary_dir = app / "Contents/Helpers"
    engine = binary_dir / "ruwac"
    binaries = [app / name for name in native_paths]
    if set(binary_dir.iterdir()) != set(binaries[1:]):
        raise RuntimeError("Expected one app executable and its three native helpers.")
    for binary in binaries:
        if set(read("/usr/bin/lipo", "-archs", str(binary)).split()) != set(arches):
            raise RuntimeError(f"Wrong slices in {binary.name}.")
    with (app / "Contents/Info.plist").open("rb") as stream:
        metadata = plistlib.load(stream)
    version = read(str(engine), "--port-version")
    upstream = json.loads((source / "engineering/upstream.json").read_text())
    if not re.fullmatch(re.escape(upstream["product_version"]) + r"m[1-9][0-9]*", version):
        raise RuntimeError("Packaged engine and upstream version disagree.")
    if (metadata["CFBundleShortVersionString"] != upstream["product_version"]
            or not metadata["CFBundleDisplayName"].endswith(version)):
        raise RuntimeError("Packaged application and engine version disagree.")

    python("protocol-receiver", "Tests/Fixtures/protocol.py", engine)
    python("image-staging", "Tests/Fixtures/image_stage.py", engine)
    if args.protocol_separate_account:
        python("protocol-separate-account", "Tests/Fixtures/protocol.py", engine, "--separate-account")
    with tempfile.TemporaryDirectory(prefix="rwfocus-", dir="/private/tmp") as focus_fixture:
        python("terminal-focus", "Tests/Fixtures/client_focus.py", "--binary", engine, "--evidence", focus_fixture)
    python("terminal-pty", "NativeEngine/tests/macos-session.py", engine)
    python("terminal-input-lifecycle", "Tests/Fixtures/terminal_input.py", engine)
    python("terminal-nested-mouse", "Tests/Fixtures/nested_mouse.py", engine)
    python("terminal-atomic-paste", "Tests/Fixtures/atomic_paste.py", engine)
    python("engine-checkpoint-consistency", "Tests/Fixtures/checkpoint_consistency.py", engine)
    python("terminal-multiplexer-commands", "Tests/Fixtures/multiplexer_commands.py", engine)
    if args.previous_engine:
        python("terminal-multiplexer-commands-previous", "Tests/Fixtures/multiplexer_commands.py",
               engine, "--daemon-binary", args.previous_engine)
    python("terminal-styled-history", "Tests/Fixtures/styled_history.py", engine)
    if args.previous_engine:
        python("terminal-styled-history-previous", "Tests/Fixtures/styled_history.py",
               engine, "--history-engine", args.previous_engine)
    python("files-loopback", "NativeFiles/tests/loopback.py", binary_dir / "ruwac-macos-files", executables[0])
    python("rdp-loopback", "NativeRDP/tests/loopback.py", binary_dir / "ruwac-macos-rdp", rdp_peer)
    resources = app / "Contents/Resources/Resources"
    python("fedora-copr-fixture", "Tests/Fixtures/copr_update.py", resources / "RemoteRUWACSetup.sh")
    python("providers-generated", "Tests/provider-launch-fixture.py",
           resources / "PersistentAgent.py", resources / "ProviderBootstrap.py")
    python("provider-pty-shutdown-output", "Tests/Fixtures/test-provider-pty.py")
    python("provider-pty", "Tests/Fixtures/provider_pty.py", engine, resources / "PersistentAgent.py")
    if args.previous_engine:
        python("packaged-gui-coexistence", "NativeEngine/tests/macos-gui-cli.py", app, args.previous_engine)
    run("development-archive", ["bash", "Distribution/package-app.sh", str(app), str(output / "archives")])
    zip_file = next((output / "archives").glob("*.zip"))
    unpacked = output / "archive-check"
    unpacked.mkdir()
    run("unpack-development-archive", ["/usr/bin/ditto", "-x", "-k", str(zip_file), str(unpacked)])
    run("verify-development-archive", ["/usr/bin/codesign", "--verify", "--deep", "--strict", str(unpacked / "RUWAC.app")])
    checkpoint["active_check"] = "bundle-provenance"
    write_receipt(output, checkpoint)
    for binary in binaries:
        if hash_file(unpacked / "RUWAC.app" / binary.relative_to(app)) != hash_file(binary):
            raise RuntimeError("Archive changed an executable.")

    if any(hash_file(path) != compatibility_hashes[name] for name, path in compatibility.items()):
        raise RuntimeError("A compatibility executable changed during verification.")
    resources_sha256 = verify_app_resources(source, tested_app, app, unpacked / "RUWAC.app")
    notices_path = Path("Contents/Resources/NativeHelperNotices.zip")
    notices_sha256 = hash_file(helpers / notices_path.name)
    if any(hash_file(bundle / notices_path) != notices_sha256 for bundle in (tested_app, app, unpacked / "RUWAC.app")):
        raise RuntimeError("The bundled native helper notices differ from the generated build notices.")
    receipt = {
        "native_helper_notices_sha256": notices_sha256,
        "compatibility_executables_sha256": compatibility_hashes,
        "driver_sha256": checkpoint["driver_sha256"], "resources_sha256": resources_sha256,
        "schema": 1, "status": "passed", "source_commit": commit, "source_tree": tree, "source_archive_sha256": hash_file(snapshot),
        "upstream_commit": upstream["commit"], "upstream_product_version": upstream["product_version"],
        "contract_revision": upstream["contract_revision"], "mac_port_version": version,
        "apple_marketing_version": metadata["CFBundleShortVersionString"], "apple_build": metadata["CFBundleVersion"],
        "built_architectures": arches, "executed_architecture": arch, "macos": checkpoint["macos"],
        **toolchain,
        "fixture_profile": "generated local SSH, PTY and RDP; simulated provider installers",
        "older_engine_tests_enabled": bool(args.older_engine), "previous_port_tests_enabled": bool(args.previous_engine),
        "checks": completed, "app_tests": app_tests, "required_app_test_results": required_results,
        "debug_test_executables_sha256": debug_hashes,
        "logs_sha256": {log.name: hash_file(log) for log in logs},
        "archive": {"name": zip_file.name, "sha256": hash_file(zip_file), "kind": "development"},
        "executables_sha256": {str(binary.relative_to(app)): hash_file(binary) for binary in binaries},
        "created_utc": datetime.now(timezone.utc).isoformat(),
    }
    if args.fedora_secret_service:
        helper = Path("Contents/Resources/Resources/RemminaCredential.py")
        tested_helper = hash_file(tested_app / helper)
        if hash_file(app / helper) != tested_helper or hash_file(unpacked / "RUWAC.app" / helper) != tested_helper:
            raise RuntimeError("The Fedora migration helper differs between the verified builds and archive.")
        receipt["fedora_secret_service"] = {"transport": "host-key-pinned OpenSSH to a disposable Fedora guest",
                                           "helper_sha256": tested_helper,
                                           "test": "retrievesTheReviewedCredentialFromFedoraSecretService"}
    if args.fedora_gnome_rdp:
        receipt["fedora_gnome_rdp"] = {"server": "GNOME Remote Desktop in a disposable Fedora guest",
                                      "tested_worker_sha256": hash_file(tested_app / "Contents/Helpers/ruwac-macos-rdp"),
                                      "test": "movesLiveFedoraGNOMEDesktopAndReceivesAnotherFrame"}
    write_receipt(output, receipt, replay_reference=checkpoint.get("reference_native_receipt_sha256"))
    print("Verified committed source and development archive; wrote receipt.json", flush=True)


@contextmanager
def peer(command, ready, log, env, *, startup_timeout=15, startup_phases=()):
    with log.open("wb") as stream:
        process = subprocess.Popen(command, env=env, stdout=stream, stderr=stream)
        try:
            deadline = time.monotonic() + startup_timeout
            while not ready.is_file():
                if process.poll() is not None or time.monotonic() >= deadline:
                    phase = ""
                    if startup_phases:
                        try:
                            value = (ready.parent / "startup-stage").read_text()
                        except (OSError, UnicodeError):
                            value = ""
                        if value in startup_phases:
                            phase = f" during {value}"
                    raise RuntimeError(f"Fixture unavailable{phase}. See {log.name}.")
                time.sleep(0.05)
            yield
        finally:
            if process.poll() is None:
                # SSH fixtures clean up their server when a stop file appears.
                if ready.name == "ready":
                    (ready.parent / "stop").touch()
                else:
                    process.terminate()
                try:
                    process.wait(timeout=6)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait(timeout=3)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("--universal", action="store_true")
    parser.add_argument("--lint", action="store_true", help="Run the native Clippy checks as well.")
    parser.add_argument("--protocol-separate-account", action="store_true",
                        help="Check protocol socket isolation using a distinct non-root account on a disposable Mac.")
    parser.add_argument("--show-failures", action="store_true",
                        help="Print a short failing check log in controlled CI environments.")
    parser.add_argument("--expect-arch", choices=["arm64", "x86_64"])
    parser.add_argument("--replay-environment", type=Path, metavar="RECEIPT",
                        help="Require the exact source, executing architecture and build tools in a native receipt.")
    parser.add_argument("--swift-packages", type=lambda value: Path(value).resolve())
    parser.add_argument("--older-engine", type=lambda value: Path(value).resolve())
    parser.add_argument("--previous-engine", type=lambda value: Path(value).resolve())
    parser.add_argument("--fedora-secret-service", type=lambda value: Path(value).resolve(),
                        help="Require native credential retrieval against an isolated Fedora guest descriptor.")
    parser.add_argument("--fedora-gnome-rdp", type=lambda value: Path(value).resolve(),
                        help="Require native RDP view and resize verification against a Fedora GNOME guest.")
    args = parser.parse_args()
    checkpoint = {}
    try:
        verify(args, checkpoint)
    except (KeyError, ValueError, RuntimeError, subprocess.SubprocessError, OSError) as error:
        if checkpoint:
            checkpoint["status"] = "failed"
            checkpoint["failure_type"] = type(error).__name__
            if isinstance(error, subprocess.CalledProcessError):
                checkpoint["exit_status"] = error.returncode
            write_receipt(args.output.resolve(), checkpoint)
        parser.exit(1, f"{error}\n")
