import AppKit
import Foundation
import Testing
@testable import RUWAC

@MainActor
struct PrimaryRelayTests {
    @Test(.enabled(if: ProcessInfo.processInfo.environment["RUWAC_WINDOW_FIXTURE_ACCEPTED"] != nil))
    func deliversOnlyTheConfirmedMousePairToTheAuthenticatedRDPServer() async throws {
        let fixture = try #require(ProcessInfo.processInfo.environment["RUWAC_WINDOW_FIXTURE_ACCEPTED"])
        let network = URL(filePath: fixture).deletingLastPathComponent()
        let server = try JSONDecoder().decode(RDPFixturePorts.self, from: Data(contentsOf: network.appending(path: "server-ready.json")))
        let port = try #require(server.ports.dropFirst().first)
        var settings = try fixtureMachine().profile.rdp
        let trust = try #require(settings.trust)
        let originalPort = try #require(settings.port)
        settings.port = port
        settings.trust = trust.replacingOccurrences(of: "@\(originalPort):", with: "@\(port):")
        settings.reconnect = false
        let worker = RDPWorker()
        defer { worker.close() }
        try worker.start(settings: settings, password: "generated-local-only")
        try await wait("authenticated RDP framebuffer") { worker.phase == "connected" && worker.frame != nil }
        let image = try #require(worker.frame)
        #expect(worker.hasRemoteFrame)

        let root = try temporaryDirectory()
        defer { try? FileManager.default.removeItem(at: root) }
        let transcript = root.appending(path: "pointer.jsonl")
        let waiting = transcript.appendingPathExtension("waiting")
        let allow = transcript.appendingPathExtension("allow")
        let receipt = network.appending(path: "input-\(port).mouse.json")
        func buttons() -> [String] {
            let events = (try? JSONDecoder().decode(RDPMouseReceipt.self, from: Data(contentsOf: receipt)))?.events ?? []
            return events.filter { $0.hasPrefix("Middle") }
        }

        let relay = PrimaryRelay()
        defer { relay.stop() }
        relay.start(try launch(transcript: transcript, legacy: false)) { _, _ in }
        relay.tick(.init(send: true, receive: false, revision: 1))
        try await wait("selection relay approval and mode exchange") { relay.state == .approvalNeeded && (try? frames(transcript).contains { $0["type"] as? String == "mode" }) == true }
        relay.authorize()
        try await wait("selection relay enrollment") { relay.state == .ready }

        var foreground = true
        let bounds = NSRect(x: 0, y: 0, width: 640, height: 360)
        let window = NSWindow(contentRect: bounds, styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        defer { window.close() }
        let canvas = RDPImageView(frame: bounds, isWindowActive: { _ in foreground })
        window.contentView = canvas
        canvas.display = .stretch
        var nativeMouse: [Pointer] = []
        canvas.send = { input, droppable in
            if let action = input["action"] as? String, action.hasPrefix("middle_"),
               let x = input["x"] as? Int, let y = input["y"] as? Int {
                nativeMouse.append(Pointer(action: action, x: x, y: y))
            }
            worker.send(input, droppable: droppable)
        }
        canvas.focusChanged = { worker.send(["kind": "focus", "active": $0]) }
        canvas.selectionPaste = { _, current, finish in
            relay.paste("Hold receiver confirmation", current: current, finish: finish)
            return true
        }
        canvas.update(image: image, selected: true)
        try #require(window.makeFirstResponder(canvas))
        try await wait("RDP canvas focus") { canvas.hasSelectionFocus }
        try await verifyForwardedKeys(window: window, canvas: canvas, receipt: network.appending(path: "input-\(port).keys.json"))
        let down = try middle(.otherMouseDown, at: NSPoint(x: 80, y: 100))
        let up = try middle(.otherMouseUp, at: NSPoint(x: 120, y: 140))

        canvas.otherMouseDown(with: down)
        canvas.otherMouseUp(with: up)
        try await wait("first receiver confirmation request") { FileManager.default.fileExists(atPath: waiting.path) }
        #expect(buttons().isEmpty && nativeMouse.isEmpty)
        try Data().write(to: allow)
        try await wait("first confirmed middle-button pair") { buttons().count >= 2 }
        #expect(buttons() == ["MiddlePressed", "MiddleReleased"])
        #expect(nativeMouse == [Pointer(action: "middle_down", x: image.width * 80 / 640, y: image.height * 260 / 360),
                                 Pointer(action: "middle_up", x: image.width * 120 / 640, y: image.height * 220 / 360)])

        try FileManager.default.removeItem(at: waiting)
        try FileManager.default.removeItem(at: allow)
        canvas.otherMouseDown(with: down)
        canvas.otherMouseUp(with: up)
        try await wait("second receiver confirmation request") { FileManager.default.fileExists(atPath: waiting.path) }
        foreground = false
        canvas.deactivate()
        relay.tick(.init())
        try Data().write(to: allow)
        try await wait("relay cancellation after focus loss") { (try? frames(transcript).contains { $0["type"] as? String == "cancel" }) == true }
        #expect(buttons() == ["MiddlePressed", "MiddleReleased"])
        #expect(nativeMouse.count == 2)

        foreground = true
        canvas.selectionPaste = nil
        canvas.otherMouseDown(with: down)
        canvas.otherMouseUp(with: up)
        try await wait("unrelayed middle-button pair") { buttons().count >= 4 }
        #expect(buttons() == ["MiddlePressed", "MiddleReleased", "MiddlePressed", "MiddleReleased"])
    }

    private func verifyForwardedKeys(window: NSWindow, canvas: RDPImageView, receipt: URL) async throws {
        let shortcuts = WorkspaceShortcutView(frame: .zero, isWindowActive: { _ in true })
        canvas.addSubview(shortcuts)
        defer { shortcuts.stop(); shortcuts.removeFromSuperview() }
        shortcuts.tabCount = 2
        var selected: [Int] = []
        shortcuts.selectTab = { selected.append($0) }
        let left = NSEvent.ModifierFlags(rawValue: NSEvent.ModifierFlags.option.rawValue | WorkspaceShortcutView.leftOptionMask)
        let right = NSEvent.ModifierFlags(rawValue: NSEvent.ModifierFlags.option.rawValue | WorkspaceShortcutView.rightOptionMask)
        func send(_ type: NSEvent.EventType, _ key: UInt16, _ flags: NSEvent.ModifierFlags, _ at: Double) throws {
            let event = try #require(NSEvent.keyEvent(with: type, location: .zero, modifierFlags: flags, timestamp: at,
                windowNumber: window.windowNumber, context: nil, characters: key == 18 ? "1" : "",
                charactersIgnoringModifiers: key == 18 ? "1" : "", isARepeat: false, keyCode: key))
            guard let routed = shortcuts.handle(event) else { return }
            switch type {
            case .keyDown: canvas.keyDown(with: routed)
            case .keyUp: canvas.keyUp(with: routed)
            default: canvas.flagsChanged(with: routed)
            }
        }
        try send(.flagsChanged, 58, left, 1)
        try send(.keyDown, 18, left, 1.1)
        try send(.keyUp, 18, left, 1.2)
        try send(.flagsChanged, 58, [], 1.3)
        try send(.flagsChanged, 61, right, 2)
        try send(.flagsChanged, 61, [], 2.1)
        #expect(shortcuts.mapsKeys && selected == [0])
        #expect(!FileManager.default.fileExists(atPath: receipt.path))

        try send(.flagsChanged, 58, left, 3)
        try send(.keyDown, 18, left, 3.1)
        try send(.keyUp, 18, left, 3.2)
        try send(.flagsChanged, 58, [], 3.3)
        try send(.flagsChanged, 61, right, 4)
        try send(.keyDown, 18, right, 4.1)
        try send(.keyUp, 18, right, 4.2)
        try send(.flagsChanged, 61, [], 4.3)

        func events() -> [RDPKey] {
            (try? JSONDecoder().decode(RDPKeyReceipt.self, from: Data(contentsOf: receipt)))?.events ?? []
        }
        try await wait("forwarded Option and number key events") { events().count >= 8 }
        #expect(events() == [
            RDPKey(code: 56, down: true, extended: false), RDPKey(code: 2, down: true, extended: false),
            RDPKey(code: 2, down: false, extended: false), RDPKey(code: 56, down: false, extended: false),
            RDPKey(code: 56, down: true, extended: true), RDPKey(code: 2, down: true, extended: false),
            RDPKey(code: 2, down: false, extended: false), RDPKey(code: 56, down: false, extended: true),
        ])
        #expect(shortcuts.mapsKeys && selected == [0])
    }

    private struct RDPKey: Decodable, Equatable { let code: Int; let down: Bool; let extended: Bool }
    private struct RDPKeyReceipt: Decodable { let events: [RDPKey] }

    private struct RDPFixturePorts: Decodable { let ports: [Int] }
    private struct RDPMouseReceipt: Decodable { let events: [String] }
    private struct Pointer: Equatable { let action: String; let x: Int; let y: Int }

    private func middle(_ type: CGEventType, at point: NSPoint) throws -> NSEvent {
        let mouse = try #require(CGEvent(mouseEventSource: nil, mouseType: type, mouseCursorPosition: .zero,
                                         mouseButton: .center))
        let origin = try #require(NSEvent(cgEvent: mouse)).locationInWindow
        mouse.location = CGPoint(x: point.x - origin.x, y: origin.y - point.y)
        let event = try #require(NSEvent(cgEvent: mouse))
        try #require(event.buttonNumber == 2)
        try #require(event.locationInWindow == point)
        return event
    }

    @Test func waitsForNativeApprovalAndConfirmationOverTheVerifiedSSHFixture() async throws {
        let root = try temporaryDirectory()
        defer { try? FileManager.default.removeItem(at: root) }
        let transcript = root.appending(path: "protocol.jsonl")
        let relay = PrimaryRelay()
        defer { relay.stop() }
        var received = [String]()
        relay.start(try launch(transcript: transcript, legacy: false)) { text, _ in received.append(text) }
        let allowed = PrimaryRelay.Access(send: true, receive: true, revision: 1)
        relay.tick(allowed)
        try await wait { relay.state == .approvalNeeded && !received.isEmpty }
        #expect(received == ["Generated Linux selection"])
        var clicks = [Bool]()
        relay.paste("Before approval", current: { true }) { clicks.append($0) }
        #expect(clicks == [false])
        #expect(!(try frames(transcript).contains { $0["type"] as? String == "prepare" }))

        relay.authorize()
        try await wait { relay.state == .ready }
        relay.paste("Denied confirmation", current: { true }) { clicks.append($0) }
        try await wait { clicks.count == 2 }
        #expect(clicks == [false, false])
        relay.paste("Generated local selection", current: { true }) { clicks.append($0) }
        try await wait { clicks.count == 3 }
        #expect(clicks == [false, false, true])
        let recorded = try frames(transcript)
        let stages = recorded.compactMap { $0["type"] as? String }.filter { ["prepare", "commit", "confirm"].contains($0) }
        #expect(stages == ["prepare", "commit", "confirm", "prepare", "commit", "confirm"])
        #expect(recorded.count(where: { $0["type"] as? String == "enroll" }) == 1)

        relay.paste("Delayed preparation", current: { true }) { clicks.append($0) }
        try await wait { (try? frames(transcript).contains { $0["text"] as? String == "Delayed preparation" }) == true }
        relay.tick(.init(send: false, receive: false, revision: 2))
        try await wait { clicks.count == 4 }
        #expect(clicks.last == false)
        try await wait { (try? frames(transcript).contains { $0["type"] as? String == "cancel" }) == true }
        #expect((try frames(transcript)).filter { $0["type"] as? String == "commit" }.count == 2)
    }

    @Test func handlesTheLegacyFocusedReceiverWithoutReplayingAStaleClick() async throws {
        let root = try temporaryDirectory()
        defer { try? FileManager.default.removeItem(at: root) }
        let transcript = root.appending(path: "legacy.jsonl")
        let relay = PrimaryRelay()
        defer { relay.stop() }
        relay.start(try launch(transcript: transcript, legacy: true)) { _, _ in }
        relay.tick(.init(send: true, receive: false, revision: 1))
        try await wait { relay.state == .ready }
        var results = [Bool]()
        relay.paste("Legacy generated text", current: { true }) { results.append($0) }
        try await wait { results.count == 1 }
        #expect(results == [true])
        var current = true
        relay.paste("Delayed preparation", current: { current }) { results.append($0) }
        try await wait { (try? frames(transcript).contains { $0["text"] as? String == "Delayed preparation" }) == true }
        current = false
        try await wait { results.count == 2 }
        #expect(results == [true, false])
        #expect(try frames(transcript).contains { ($0["paste"] as? Bool) == true && ($0["receive"] as? Bool) == false })
    }

    @Test func bundlesTheFedoraPeerForThePinnedKeyOnlyRDPHost() throws {
        var machine = Machine(name: "Generated profile", host: "other.fixture", user: "other", port: 2222)
        var profile = MachineDetails()
        profile.ssh.savedPassword = true
        profile.rdp.host = "desktop.fixture"
        profile.rdp.selectionRoute = .init(username: "linux-user", port: 3333, display: "wayland-7")
        machine.details = profile
        let command = try PrimaryRelayCommand.launch(for: machine, settings: profile.rdp)
        let remote = try #require(command.arguments.last)
        #expect(command.executable == "/usr/bin/ssh")
        #expect(command.arguments.contains("StrictHostKeyChecking=yes") && command.arguments.contains("BatchMode=yes"))
        #expect(command.arguments.contains("ForwardAgent=no") && command.arguments.contains("ClearAllForwardings=yes"))
        #expect(command.arguments.contains("desktop.fixture") && command.arguments.contains("linux-user"))
        #expect(command.arguments.contains("3333") && !command.arguments.contains("other.fixture"))
        #expect(remote.contains("wayland-7") && remote.utf8.count <= 120 * 1024)
        let payload = try #require(remote.firstMatch(of: /[A-Za-z0-9+\/]{500,}={0,2}/))
        let bytes = try #require(Data(base64Encoded: String(payload.0)))
        let modules = try JSONDecoder().decode([String: String].self, from: bytes)
        #expect(Set(modules.keys) == ["compositor_identity", "native_publisher", "framed_publisher", "legacy_primary", "primary_native_peer", "primary_entry"])
        #expect(modules["primary_entry"]?.contains("native_available") == true)
    }

    @Test func preservesTheCurrentSelectionAndRecognizesItsRemoteDesktop() throws {
        let window = NSWindow(contentRect: .zero, styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        defer { window.close() }
        let selections = WorkspaceSelection(foreground: { window })
        let original = UUID()
        let other = UUID()
        let clipboard = NSPasteboard.general.changeCount
        selections.remember("Generated local selection")
        selections.rememberRemote("Stale initial snapshot", from: original, initial: true)
        #expect(selections.selection(in: window, for: original)?.text == "Generated local selection")
        selections.rememberRemote("Generated remote selection", from: original, initial: false)
        #expect(selections.text(in: window) == "Generated remote selection")
        #expect(selections.selection(in: window, for: original) == nil)
        #expect(selections.selection(in: window, for: other)?.text == "Generated remote selection")
        #expect(NSPasteboard.general.changeCount == clipboard)
    }

    private func launch(transcript: URL, legacy: Bool) throws -> TerminalLaunch {
        let arguments = ["/usr/bin/python3", "-u", "-c", Self.fixture, transcript.path, legacy ? "legacy" : "native"]
        if ProcessInfo.processInfo.environment["RUWAC_WINDOW_FIXTURE_PLIST"] != nil {
            return TerminalLaunch(arguments: try fixtureMachine().sshArguments() + [TerminalLaunch.shell(arguments)])
        }
        return TerminalLaunch(executable: arguments[0], arguments: Array(arguments.dropFirst()))
    }

    private func fixtureMachine() throws -> Machine {
        let source = try #require(ProcessInfo.processInfo.environment["RUWAC_WINDOW_FIXTURE_PLIST"])
        let data = try Data(contentsOf: URL(filePath: source))
        let settings = try PropertyListDecoder().decode([String: Data].self, from: data)
        let inventory = try #require(settings["mac-machines-v1"])
        return try #require(JSONDecoder().decode([Machine].self, from: inventory).first)
    }

    private func temporaryDirectory() throws -> URL {
        let root = FileManager.default.temporaryDirectory.appending(path: "ruwac-selection-" + UUID().uuidString)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: false,
                                                attributes: [.posixPermissions: 0o700])
        return root
    }

    private func frames(_ path: URL) throws -> [[String: Any]] {
        try String(contentsOf: path, encoding: .utf8).split(separator: "\n").compactMap { line in
            try JSONSerialization.jsonObject(with: Data(line.utf8)) as? [String: Any]
        }
    }

    private struct FixtureTimeout: LocalizedError {
        let phase: String
        var errorDescription: String? { "Timed out waiting for \(phase)." }
    }

    private func wait(_ phase: String = "the generated selection relay", _ condition: () -> Bool) async throws {
        let deadline = ContinuousClock.now + .seconds(8)
        while !condition() {
            guard ContinuousClock.now < deadline else { throw FixtureTimeout(phase: phase) }
            try await Task.sleep(for: .milliseconds(25))
        }
    }

    private static let fixture = #"""
    import json,os,sys,time
    mode=sys.argv[2]
    def emit(**fields): print(json.dumps(fields),flush=True)
    if mode=='legacy': emit(type='hello')
    else: emit(type='hello',protocol=3,publisher='native-primary',max_offer_bytes=131072,
               prepare_commit=True,confirm_before_input=True,observes_selection=True)
    registered=False
    observed=False
    offers={}
    with open(sys.argv[1],'w') as record:
        for line in sys.stdin:
            frame=json.loads(line)
            record.write(json.dumps(frame)+'\n')
            record.flush()
            kind,epoch=frame['type'],frame['epoch']
            if kind=='mode':
                if mode=='native': emit(type='mode-result',epoch=epoch,ok=True,registered=registered)
                if frame.get('observe') and not observed:
                    observed=True
                    emit(type='text',epoch=epoch,text='Generated Linux selection',initial=False)
                continue
            identifier=frame['id']
            if kind=='enroll': registered=True
            if kind in ('prepare','offer'):
                offers[identifier]=frame['text']
                if frame['text']=='Delayed preparation': time.sleep(0.3)
            ok=kind!='confirm' or offers.get(identifier)!='Denied confirmation'
            if kind=='confirm' and offers.get(identifier)=='Hold receiver confirmation':
                with open(sys.argv[1]+'.waiting','w'): pass
                end=time.monotonic()+3
                while not os.path.exists(sys.argv[1]+'.allow') and time.monotonic()<end: time.sleep(0.02)
                ok=os.path.exists(sys.argv[1]+'.allow')
            emit(type=kind+'-result',epoch=epoch,id=identifier,ok=ok)
    """#
}
