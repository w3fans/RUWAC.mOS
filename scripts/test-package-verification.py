"""Exercise the distribution gate with generated bundles and simulated Apple tool output."""
from pathlib import Path
import hashlib
import os
import sys
import plistlib
import subprocess
import tempfile

source = (Path(__file__).resolve().parents[1] / "Distribution/package-app.sh").read_text()
tools = ("/usr/bin/codesign", "/usr/bin/xcrun", "/usr/sbin/spctl", "/usr/bin/ditto", "/usr/bin/lipo", "/usr/libexec/PlistBuddy")
script = r'''#!/usr/bin/python3
from pathlib import Path
import os, plistlib, shutil, sys
tool = Path(sys.argv[0]).name
args = sys.argv[1:]
role = os.environ.get("CANDIDATE_CASE", "good")
with open(os.environ["CANDIDATE_LOG"], "a") as log:
    log.write(tool + " " + " ".join(args) + "\n")
if tool == "PlistBuddy":
    with open(args[-1], "rb") as stream:
        print(plistlib.load(stream)[args[1].split(":")[-1]])
elif tool == "codesign" and "-dv" in args:
    is_helper = any(x in args[-1] for x in ("ruwac-macos-files", "ruwac-macos-rdp"))
    authority = "Apple Development" if is_helper and role == "wrong-authority" else "Developer ID Application: Fixture"
    intel = args[args.index("--arch") + 1] == "x86_64"
    missing_runtime = intel and role == "missing-runtime" and is_helper
    flags = "0x0(none)" if missing_runtime else "0x10000(runtime)"
    print("CodeDirectory v=20500 flags=" + flags + " hashes=3+2", file=sys.stderr)
    print("Authority=" + authority, file=sys.stderr)
    print("TeamIdentifier=" + ("UNRELATED1" if intel and is_helper and role == "wrong-team" else "ABCD123456"), file=sys.stderr)
elif tool == "lipo":
    print("arm64" if role == "missing-slice" and "ruwac-macos-rdp" in args[-1] else "arm64 x86_64")
elif tool == "xcrun" and args[0] == "vtool":
    assert args[1] == "-arch" and args[3] == "-show-build"
    arch, binary = args[2], Path(args[-1])
    assert binary.is_file() and binary.name in {"RUWAC", "ruwac", "ruwac-macos-files", "ruwac-macos-rdp"}
    if role == "missing-deployment":
        sys.exit(0)
    print("Load command 9")
    if role == "legacy-deployment" and arch == "x86_64":
        print("      cmd LC_VERSION_MIN_MACOSX")
        print("  cmdsize 16")
        print("  version 13.6")
        print("      sdk 14.0")
    else:
        platform = "IOS" if role == "foreign-platform" else "MACOS"
        minimum = "14.0"
        if role == "newer-arm-app" and arch == "arm64" and binary.name == "RUWAC":
            minimum = "14.0.1"
        if role == "newer-intel-helper" and arch == "x86_64" and binary.name == "ruwac-macos-rdp":
            minimum = "14.1"
        if role == "newer-extracted-helper" and "extracted" in binary.parts and arch == "x86_64":
            minimum = "26.0"
        if role == "malformed-deployment":
            minimum = "unknown"
        print(f"      cmd LC_BUILD_VERSION\n  cmdsize 32\n platform {platform}\n    minos {minimum}")
        print("      sdk 26.0\n   ntools 1\n     tool LD\n  version 123.0")
elif tool == "ditto":
    if args[0] == "-c":
        shutil.make_archive(args[-1].removesuffix(".zip"), "zip", root_dir=Path(args[-2]).parent, base_dir="RUWAC.app")
    else:
        shutil.unpack_archive(args[-2], args[-1])
        bundle = Path(args[-1]) / "RUWAC.app"
        for binary in [bundle / "Contents/MacOS/RUWAC", *(bundle / "Contents/Helpers").iterdir()]:
            binary.chmod(0o755)
        if role == "tampered":
            (bundle / "Contents/Helpers/ruwac").write_text("tampered")
        if role == "altered-resource":
            (bundle / "Contents/Resources/fixture.txt").write_text("different resource bytes")
        if role == "extra-resource":
            (bundle / "Contents/Resources/extra.txt").write_text("unexpected packaged file")
elif role == "missing-ticket" and tool == "xcrun" and "extracted" in args[-1]:
    sys.exit(1)
elif role == "gatekeeper" and tool == "spctl" and "extracted" in args[-1]:
    sys.exit(1)
'''
with tempfile.TemporaryDirectory() as work:
    root = Path(work).resolve()
    for command in tools:
        mock = root / Path(command).name
        mock.write_text(script.replace("/usr/bin/python3", sys.executable, 1))
        mock.chmod(0o700)
        source = source.replace(command, str(mock))
    shell = root / "package-app.sh"
    shell.write_text(source)
    app = root / "RUWAC.app"
    contents = app / "Contents"
    exes = [contents / "MacOS/RUWAC", *(contents / "Helpers" / name for name in ("ruwac", "ruwac-macos-files", "ruwac-macos-rdp"))]
    for exe in exes:
        exe.parent.mkdir(exist_ok=True, parents=True)
        exe.write_text(exe.name)
        exe.chmod(0o755)
    resource = contents / "Resources/fixture.txt"
    resource.parent.mkdir()
    resource.write_text("original resource")
    deployment_failures = {"missing-deployment", "foreign-platform", "newer-arm-app", "newer-intel-helper",
                           "newer-extracted-helper", "malformed-deployment"}
    for case in ("good", "legacy-deployment", "wrong-id", "wrong-authority", "wrong-team", "tampered", "altered-resource",
                 "extra-resource", "missing-ticket", "gatekeeper", "symlink", "missing-slice", "missing-runtime",
                 *sorted(deployment_failures)):
        (contents / "Info.plist").write_bytes(plistlib.dumps({
            "CFBundleShortVersionString": "0.4.94",
            "LSMinimumSystemVersion": "14.0",
            "CFBundleIdentifier": "com.pzb.ruwac.mac.verify" if case == "wrong-id" else "com.pzb.ruwac.mac",
        }))
        if exes[-1].is_symlink():
            exes[-1].unlink()
            exes[-1].write_text(exes[-1].name)
            exes[-1].chmod(0o755)
        if case == "symlink":
            exes[-1].unlink()
            exes[-1].symlink_to(exes[1])
        out = root / case
        log = root / f"{case}.log"
        result = subprocess.run(["/bin/bash", str(shell), str(app), str(out), "--distribution"],
                                env={**os.environ, "CANDIDATE_CASE": case, "CANDIDATE_LOG": str(log)},
                                capture_output=True)
        if case in {"good", "legacy-deployment"}:
            assert result.returncode == 0, result.stderr
            zip_path = out / "RUWAC-macOS-0.4.94.zip"
            digest, name = zip_path.with_suffix(".zip.sha256").read_text().split()
            assert digest == hashlib.sha256(zip_path.read_bytes()).hexdigest() and name == zip_path.name
            calls = log.read_text()
            assert calls.count("--arch arm64 ") == calls.count("--arch x86_64 ") == 8
            assert calls.count("stapler validate") == calls.count("--assess --type execute") == 2
            assert calls.count("vtool -arch arm64") == calls.count("vtool -arch x86_64") == 8
        else:
            assert result.returncode != 0 and (not out.exists() or not list(out.iterdir())), case
            if case in deployment_failures:
                assert b"compatible with the bundle minimum 14.0" in result.stderr, result.stderr
            if case in {"tampered", "altered-resource", "extra-resource"}:
                assert b"The extracted application differs from the verified bundle." in result.stderr, result.stderr
        print(f"{case} passed")
