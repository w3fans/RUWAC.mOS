#!/bin/bash
set -euo pipefail
umask 077
variant=${1:-}
case "$variant" in
    open-alone|order-out) ;;
    *) printf '%s\n' 'Choose an isolated Open or AppKit sheet-cleanup probe.' >&2; exit 2;;
esac

source_root=$(cd "$(dirname "$0")/.." && pwd)
probe=$(mktemp -d /private/tmp/ruwac-panel-probe.XXXXXXXX)
mkdir "$probe/App" "$probe/Tests"
cp "$source_root/App/FileTransferPicker.swift" "$source_root/App/FilePanelBridge.h" \
    "$source_root/App/FilePanelBridge.m" "$probe/App/"
python3 -B - "$source_root" "$probe" "$variant" <<'PY'
from pathlib import Path
import sys
source, probe = map(Path, sys.argv[1:3])
if sys.argv[3] == "order-out":
    picker = probe / "App/FileTransferPicker.swift"
    implementation = picker.read_text()
    anchor = "panel.beginSheetModal(for: owner) { response in\n"
    assert implementation.count(anchor) == 1
    picker.write_text(implementation.replace(anchor, anchor + "            panel.orderOut(nil)\n"))
test = (source / "Tests/FileTransferPickerTests.swift").read_text()
head, rest = test.split('    @Test(.enabled(', 1)
wait = rest[rest.index('    private func wait('):]
anchor = '    @Test func configuresNativePanelsForEachDirection() throws {'
assert head.count(anchor) == 1
head = head.replace(anchor, anchor + """
        let owner = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 640, height: 420),
                             styleMask: [.titled], backing: .buffered, defer: false)
        owner.isReleasedWhenClosed = false
        owner.makeKeyAndOrderFront(nil)
        defer { owner.close() }
""")
(probe / "Tests/FileTransferPickerTests.swift").write_text(head + wait)
PY
cat > "$probe/App/ProbeModels.swift" <<'SWIFT'
import Foundation
import SwiftUI

@main
struct ProbeApp: App {
    var body: some Scene {
        WindowGroup("Native file panel fixture") { Color.clear }
    }
}

struct RemoteDirectory {
    let path: String
    let parent: String
    let entries: [RemoteFile]
    let truncated: Bool
    func appending(_ name: String) -> String { path + "/" + name }
}

struct RemoteFile {
    let name: String
    let directory: Bool
    let link: Bool
    let size: UInt64?
}

struct FileTransferCopy {
    enum Method { case sftp, rsync }
    let method: Method
    let local: URL
    let remote: String
    let upload: Bool
    var overwrite: Bool { false }
}

enum DesktopError: Error {
    case failed(String), invalidReply, timeout
}

enum Machine {
    static func singleLine(_ value: String, limit: Int) -> Bool {
        value.utf8.count <= limit && value.rangeOfCharacter(from: .newlines) == nil
    }
}
SWIFT
cat > "$probe/project.yml" <<'YAML'
name: RUWACFilePanelProbe
options:
  deploymentTarget:
    macOS: '14.0'
settings:
  base:
    SWIFT_VERSION: '6.0'
    GENERATE_INFOPLIST_FILE: YES
    CODE_SIGN_IDENTITY: '-'
targets:
  App:
    type: application
    platform: macOS
    sources: [App]
    settings:
      base:
        PRODUCT_NAME: RUWAC
        SWIFT_OBJC_BRIDGING_HEADER: App/FilePanelBridge.h
        PRODUCT_BUNDLE_IDENTIFIER: org.example.ruwac-file-panel-probe
  RUWACMacTests:
    type: bundle.unit-test
    platform: macOS
    sources: [Tests]
    dependencies:
      - target: App
    settings:
      base:
        PRODUCT_BUNDLE_IDENTIFIER: org.example.ruwac-file-panel-probe.tests
        TEST_HOST: $(BUILT_PRODUCTS_DIR)/RUWAC.app/Contents/MacOS/RUWAC
schemes:
  RUWACFilePanelProbe:
    build:
      targets:
        App: all
    test:
      targets: [RUWACMacTests]
YAML
cd "$probe"
arch=$(uname -m)
[[ "$(sysctl -in sysctl.proc_translated)" != 1 ]]
printf 'Native AppKit owning-window probe architecture %s\n' "$arch"
sw_vers -productVersion
xcodebuild -version
printf 'Panel comparison %s\n' "$variant"
xcodegen generate
python3 -B - "$source_root" "$probe" "$arch" "$variant" <<'PY'
import importlib.util
from pathlib import Path
import re
import subprocess
import sys
import time

source, output = map(Path, sys.argv[1:3])
sys.path.insert(0, str(source / "scripts"))
spec = importlib.util.spec_from_file_location("verifier", source / "scripts/verify-macos.py")
verifier = importlib.util.module_from_spec(spec)
spec.loader.exec_module(verifier)
started = time.time()
results = output / "app.xcresult"
log = output / "app-tests.log"
command = ["xcodebuild", "-project", "RUWACFilePanelProbe.xcodeproj",
           "-scheme", "RUWACFilePanelProbe", "test", "-destination",
           "platform=macOS,arch=" + sys.argv[3], "-parallel-testing-enabled", "NO",
           "-derivedDataPath", str(output / "debug"), "-resultBundlePath", str(results)]
isolated = sys.argv[4] == "open-alone"
if isolated:
    command.append("-only-testing:RUWACMacTests/FileTransferPickerTests/cancelsTheOwningWindowsNativeOpenSheet()")
with log.open("wb") as stream:
    process = subprocess.run(command, stdout=stream, stderr=subprocess.STDOUT)
for line in log.read_text(errors="replace").splitlines():
    if re.match(r"^(?:[✔✘◇] Test |\*\* TEST )", line):
        print(line)
if process.returncode:
    if results.is_dir():
        for failure in verifier.test_results(results)["testFailures"]:
            print("XCTest test:", failure.get("testIdentifierString", "unknown"), failure.get("failureText", ""))
    verifier.print_xctest_crashes(results, output, started)
    sys.exit(process.returncode)
summary = verifier.test_results(results)
assert summary["passedTests"] == (1 if isolated else 4) and not summary["failedTests"] and not summary["skippedTests"]
PY
