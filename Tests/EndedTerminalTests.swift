import AppKit
import SwiftTerm
import Testing
@testable import RUWAC

@MainActor
struct EndedTerminalTests {
    @Test func ordinarySSHUsesADirectTerminalAndRestoresDisconnected() async throws {
        let machine = Machine(name: "Generated SSH", host: "ssh.fixture", user: "fixture")
        let suite = "RUWACDirectSSH.\(UUID())"
        let preferences = try #require(UserDefaults(suiteName: suite))
        defer { preferences.removePersistentDomain(forName: suite) }
        let inventory = WorkspaceInventory()
        defer { inventory.closeConnections() }
        inventory.machineStore = MachineLibraryStore(preferences: preferences)
        try inventory.machineStore.addQuickMachine(machine)
        let tab = WorkspaceTab(title: machine.name, icon: "terminal", content: try .ssh(to: machine, autoConnect: true))
        inventory.adopt(tab)
        guard case .sshTerminal(let launch, let target, _) = tab.content else {
            Issue.record("Expected a direct SSH terminal")
            return
        }
        #expect(launch.executable == "/usr/bin/ssh" && launch.isSSH)
        #expect(launch.arguments.last == machine.host && target == machine.id)
        #expect(tab.state.session == nil && tab.state.sessionSocket == nil)

        let recorded = tab.saved
        #expect(recorded.kind == .sshTerminal && recorded.machine == machine.id && recorded.session == nil)
        let saved = SavedWorkspace(name: "Generated", tabs: [recorded], selected: recorded.id)
        let restored = WorkspaceInventory()
        defer { restored.closeConnections() }
        restored.apply(try JSONDecoder().decode(SavedWorkspace.self, from: JSONEncoder().encode(saved)),
                       machines: [machine])
        let reopened = try #require(restored.tabs.first)
        #expect(reopened.state.sshConnection == nil && reopened.remoteTerminal)

        let first = try #require(tab.state.sshConnection)
        let fixture = TerminalLaunch(executable: "/bin/sh", arguments: ["-c", "exit 0"])
        let surface = tab.state.terminal(for: fixture)
        let (shown, mount) = window()
        defer { shown.close() }
        mount.attach(surface, owned: false)
        try await waitUntil { tab.state.terminalEnded && !surface.view.process.running }
        inventory.machineStore.edit { $0[0].port = 2222 }
        await tab.recoverTerminal(.recreate)
        #expect(tab.state.sshConnection == first && tab.state.terminalEnded)
        #expect(tab.state.recoveryIssue != nil && tab.state.terminal(for: fixture) === surface)
        inventory.machineStore.edit { $0[0] = machine }
        await tab.recoverTerminal(.recreate, openEngine: {
            Issue.record("A direct SSH reconnect must not open the local engine")
            throw DesktopError.invalidTarget
        })
        #expect(tab.state.sshConnection != first && !tab.state.terminalEnded)
        #expect(tab.state.recoveryIssue == nil)
        #expect(tab.state.session == nil && tab.state.daemonLaunch == nil)
    }

    @Test func restoredSSHRechecksTheSavedMachineWhenConnectIsPressed() async throws {
        let suite = "RUWACRestoredSSH.\(UUID())"
        let preferences = try #require(UserDefaults(suiteName: suite))
        defer { preferences.removePersistentDomain(forName: suite) }
        let machine = Machine(name: "Generated SSH", host: "ssh.fixture", user: "fixture")
        let record = SavedWorkspace.Tab(kind: .sshTerminal, title: machine.name, machine: machine.id)
        let inventory = WorkspaceInventory()
        defer { inventory.closeConnections() }
        inventory.machineStore = MachineLibraryStore(preferences: preferences)
        inventory.apply(SavedWorkspace(name: "Fixture", tabs: [record], selected: record.id), machines: [machine])
        let tab = try #require(inventory.tabs.first)

        var changed = machine
        var profile = changed.profile
        profile.ssh.startupCommand = "printf changed"
        changed.details = profile
        let replacement = Machine(name: machine.name, host: machine.host, user: machine.user)
        for rows: [Machine] in [[], [replacement], [changed]] {
            inventory.machineStore.edit { $0 = rows }
            await tab.recoverTerminal(.recreate)
            #expect(tab.state.sshConnection == nil && tab.state.recoveryIssue != nil)
            #expect(tab.saved == record)
        }

        inventory.machineStore.edit { $0 = [machine] }
        inventory.machineStore.toggleFavorite(machine.id)
        await tab.recoverTerminal(.recreate)
        let connection = try #require(tab.state.sshConnection)
        #expect(tab.state.recoveryIssue == nil && tab.state.session == nil)
        await tab.recoverTerminal(.recreate)
        #expect(tab.state.sshConnection == connection)
    }

    @Test func hostedRecoveryActionReachesItsEndedTab() async throws {
        let (root, engine, daemon) = try startDaemon()
        defer { try? FileManager.default.removeItem(at: root) }
        defer { if daemon.isRunning { daemon.terminate() }; daemon.waitUntilExit() }
        try await waitUntil { FileManager.default.fileExists(atPath: engine.socket) }

        let command = TerminalLaunch(executable: "/bin/sh", arguments: ["-c", "exit 0"])
        let created = try await engine.create(name: "Ended", command: command, keepEnded: true)
        let inventory = WorkspaceInventory(detached: true)
        defer { inventory.closeConnections() }
        let tab = WorkspaceTab(title: "Ended", icon: "terminal", content: .terminal(created.launch),
                               session: created.session, sessionSocket: created.socket,
                               restoredLaunch: { throw DesktopError.failed("Generated recovery request") })
        inventory.adopt(tab)
        let (shown, mount) = window()
        defer { shown.close() }
        let surface = tab.state.terminal(for: created.launch)
        mount.attach(surface, owned: false)
        try await waitUntil { tab.state.terminalEnded && !surface.view.process.running }

        tab.hostingView.rootView.recovery(.recreate)
        try await waitUntil { tab.state.recoveryIssue == "Generated recovery request" }
        #expect(!tab.state.recoveringTerminal && tab.state.terminalEnded)
        #expect(inventory.tabs.map(\.id) == [tab.id])
    }

    @Test func preservesCompletedOutputAndRecoversOnlyTheChosenTerminal() async throws {
        let (root, engine, daemon) = try startDaemon()
        defer { try? FileManager.default.removeItem(at: root) }
        defer { if daemon.isRunning { daemon.terminate() }; daemon.waitUntilExit() }
        try await waitUntil { FileManager.default.fileExists(atPath: engine.socket) }

        let marker = "RUWAC FINAL OUTPUT"
        let command = TerminalLaunch(executable: "/bin/sh",
                                     arguments: ["-c", #"sleep .5; printf '%s\n' "$1""#, "fixture", marker])
        let created = try await engine.create(name: "Finishing command", command: command, keepEnded: true)
        let main = WorkspaceInventory()
        let moved = WorkspaceInventory(detached: true)
        let ended = WorkspaceTab(title: "Finishing command", icon: "terminal",
                                 content: .daemonTerminal(command, "Finishing command"), terminalRecipe: .local)
        ended.state.useTerminal(created)
        let neighborSession = try await engine.create(name: "Neighbor", command: TerminalLaunch(
            executable: "/bin/sleep", arguments: ["35"]), keepEnded: true)
        let neighbor = WorkspaceTab(title: "Neighbor", icon: "terminal", content: .terminal(neighborSession.launch),
                                    session: neighborSession.session, sessionSocket: neighborSession.socket)
        main.adopt(ended)
        main.adopt(neighbor)
        let split = WorkspaceLayout.tab(ended.id).joined(with: .tab(neighbor.id), along: .sideBySide)
        main.splits = [split]
        main.selected = ended.id

        let (first, firstMount) = window()
        let (second, secondMount) = window()
        defer { main.closeConnections(); moved.closeConnections(); first.close(); second.close() }
        let surface = ended.state.terminal(for: created.launch)
        firstMount.attach(surface, owned: false)
        try await waitUntil { ended.state.terminalEnded && !surface.view.process.running }
        #expect(displayedText(surface).contains(marker))
        let endedRoute = try #require(ended.state.draftDestination)
        let panes = try await engine.client.panes(in: endedRoute.session, on: .local)
        #expect(panes.count == 1 && panes.first?.pane.ended == true)

        let checkpoint = try #require(main.checkpoint)
        let restored = WorkspaceInventory()
        defer { restored.closeConnections() }
        let decoded = try JSONDecoder().decode(SavedWorkspace.self, from: JSONEncoder().encode(checkpoint))
        restored.apply(decoded, machines: [], localEngine: engine)
        let reopened = try #require(restored.tabs.first { $0.id == ended.id })
        let restoredLaunch = try #require(terminalLaunch(reopened))
        let replay = reopened.state.terminal(for: restoredLaunch)
        let (third, thirdMount) = window()
        thirdMount.attach(replay, owned: false)
        defer { third.close() }
        try await waitUntil { reopened.state.terminalEnded && !replay.view.process.running }
        #expect(displayedText(replay).contains(marker))
        #expect(reopened.saved.terminalRecipe == .local && reopened.canRecreateTerminal)

        #expect(main.move(split, to: moved))
        secondMount.attach(surface, owned: false)
        #expect(surface.view.window === second)
        #expect(displayedText(surface).contains(marker))

        await ended.recoverTerminal(.replace, openEngine: { throw DesktopError.failed("Generated creation failure") })
        #expect(ended.state.recoveryIssue == "Generated creation failure")
        #expect(moved.tabs.map(\.id) == [ended.id, neighbor.id])
        #expect(moved.splits == [split])
        #expect(ended.state.terminal(for: created.launch) === surface)

        await ended.recoverTerminal(.new, openEngine: { engine })
        #expect(moved.tabs.count == 3)
        let additional = try #require(moved.tabs.last)
        #expect(additional.id == moved.selected)
        #expect(additional.state.session != created.session && additional.state.session != neighborSession.session)
        #expect(moved.splits == [split] && displayedText(surface).contains(marker))

        await ended.recoverTerminal(.recreate, openEngine: { engine })
        let replacementLaunch = try #require(ended.state.daemonLaunch)
        #expect(ended.state.session != created.session && ended.state.recoveryIssue == nil)
        #expect(moved.tabs.first === ended && moved.splits == [split])
        let recreated = ended.state.terminal(for: replacementLaunch)
        #expect(recreated !== surface)
        secondMount.detach()
        secondMount.attach(recreated, owned: false)
        try await waitUntil { ended.state.terminalEnded && !recreated.view.process.running }
        #expect(displayedText(recreated).contains(marker))

        await ended.recoverTerminal(.replace, openEngine: { engine })
        let replacement = try #require(moved.tabs.first)
        #expect(replacement.id != ended.id && ended.owner == nil)
        #expect(moved.selected == replacement.id)
        #expect(moved.splits.first?.tabIdentity == split.tabIdentity)
        #expect(moved.splits.first?.tabIDs == [replacement.id, neighbor.id])
        #expect(moved.tabs[1] === neighbor && neighbor.state.session == neighborSession.session)
        let neighborRoute = try #require(neighbor.state.draftDestination)
        #expect(try await engine.client.panes(in: neighborRoute.session, on: .local).first?.pane.ended == false)
    }

    @Test(.enabled(if: ProcessInfo.processInfo.environment["RUWAC_WINDOW_FIXTURE_PLIST"] != nil))
    func recreatesAReopenedTerminalThroughTheSavedSSHProfile() async throws {
        let file = try #require(ProcessInfo.processInfo.environment["RUWAC_WINDOW_FIXTURE_PLIST"])
        let preferences = try PropertyListDecoder().decode([String: Data].self, from: Data(contentsOf: URL(filePath: file)))
        let profiles = try #require(preferences["mac-machines-v1"])
        var machine = try #require(JSONDecoder().decode([Machine].self, from: profiles).first)
        let marker = "VERIFIED SSH RECREATE"
        var profile = machine.profile
        profile.ssh.startupCommand = "printf '%s\\n' '\(marker)'; exit"
        machine.details = profile

        let (root, engine, daemon) = try startDaemon()
        defer { try? FileManager.default.removeItem(at: root) }
        defer { if daemon.isRunning { daemon.terminate() }; daemon.waitUntilExit() }
        try await waitUntil { FileManager.default.fileExists(atPath: engine.socket) }

        let recipe = TerminalRecipe.ssh(machine.id)
        let created = try await engine.create(name: "Generated SSH", command: recipe.launch(using: [machine]), keepEnded: true)
        let record = SavedWorkspace.Tab(kind: .localSession, title: "Generated SSH", session: created.session,
                                        terminalRecipe: recipe)
        let layout = SavedWorkspace(name: "Generated SSH", tabs: [record], selected: record.id)
        let data = try JSONEncoder().encode(layout)
        #expect(!String(decoding: data, as: UTF8.self).contains(marker))
        #expect(!String(decoding: data, as: UTF8.self).contains(machine.host))
        let inventory = WorkspaceInventory()
        defer { inventory.closeConnections() }
        inventory.apply(try JSONDecoder().decode(SavedWorkspace.self, from: data), machines: [machine], localEngine: engine)
        let reopened = try #require(inventory.tabs.first)
        let originalLaunch = try #require(terminalLaunch(reopened))
        let surface = reopened.state.terminal(for: originalLaunch)
        let (shown, mount) = window()
        defer { shown.close() }
        mount.attach(surface, owned: false)
        try await waitUntil { reopened.state.terminalEnded && !surface.view.process.running }
        #expect(displayedText(surface).contains(marker))
        #expect(reopened.remoteTerminal && reopened.canRecreateTerminal)

        await reopened.recoverTerminal(.recreate, openEngine: { engine })
        #expect(reopened.state.session != created.session && reopened.state.recoveryIssue == nil)
        let launch = try #require(reopened.state.daemonLaunch)
        let fresh = reopened.state.terminal(for: launch)
        mount.detach()
        mount.attach(fresh, owned: false)
        try await waitUntil { reopened.state.terminalEnded && !fresh.view.process.running }
        #expect(displayedText(fresh).contains(marker))

        let direct = WorkspaceTab(title: machine.name, icon: "terminal",
                                  content: try .ssh(to: machine, autoConnect: true))
        inventory.adopt(direct)
        guard case .sshTerminal(let directLaunch, _, _) = direct.content else {
            Issue.record("Expected a direct SSH terminal")
            return
        }
        let directSurface = direct.state.terminal(for: directLaunch)
        mount.detach()
        mount.attach(directSurface, owned: false)
        try await waitUntil { direct.state.terminalEnded && !directSurface.view.process.running }
        #expect(displayedText(directSurface).contains(marker))
        #expect(direct.state.session == nil && direct.saved.kind == .sshTerminal)
    }

    @Test func selectsCanonicalScrollbackFromTheMacTerminalAction() async throws {
        let (root, engine, daemon) = try startDaemon()
        defer { try? FileManager.default.removeItem(at: root) }
        defer { if daemon.isRunning { daemon.terminate() }; daemon.waitUntilExit() }
        try await waitUntil { FileManager.default.fileExists(atPath: engine.socket) }

        let marker = "Selection 漢字"
        let script = #"printf '%s\n' "$1"; i=0; while [ "$i" -lt 50 ]; do printf 'More %s\n' "$i"; i=$((i+1)); done; exec /bin/sleep 35"#
        let launch = TerminalLaunch(executable: "/bin/sh", arguments: ["-c", script, "fixture", marker])
        let created = try await engine.create(name: "Select scrollback", command: launch, keepEnded: true)
        let surface = TerminalSurface(launch: created.launch)
        let (shown, mount) = window()
        defer { surface.close(); shown.close() }
        mount.attach(surface, owned: false)
        try await waitUntil { surface.view.engineTextSelectionReady && displayedText(surface).contains("More 49") }
        #expect(!displayedText(surface).contains(marker))

        surface.view.selectTerminalText(nil)
        try await waitUntil { displayedText(surface).contains("COPY ") }
        #expect(shown.attachedSheet == nil)
        surface.view.send(txt: "g $\r")
        try await waitUntil { displayedText(surface).contains("internally") }

        struct Buffer: Decodable { var text: String }
        let buffer: Buffer = try await engine.client.request("buffer.get", params: ["session": created.session],
                                                             on: .local, socket: created.socket)
        #expect(buffer.text == marker)
        #expect(surface.view.process.running)
    }

    @Test func selectsDisplayedTextWhenThereIsNoAttachedRUWACClient() async throws {
        let marker = "Display fixture 漢字"
        let launch = TerminalLaunch(executable: "/bin/sh", arguments: [
            "-c", #"printf '%s\n' "$1"; exec /bin/cat"#, "fixture", marker,
        ])
        let surface = TerminalSurface(launch: launch)
        let (shown, mount) = window()
        let selection = WorkspaceSelection(foreground: { shown })
        defer {
            if let sheet = shown.attachedSheet { shown.endSheet(sheet) }
            surface.close()
            shown.close()
        }
        mount.attach(surface, owned: false)
        surface.view.workspaceSelection = selection
        shown.makeKeyAndOrderFront(nil)
        try await waitUntil { displayedText(surface).contains("Display fixture") }

        surface.view.selectTerminalText(nil)
        try await waitUntil { shown.attachedSheet != nil }
        let sheet = try #require(shown.attachedSheet)
        let content = try #require(sheet.contentView)
        func subview<T: NSView>(in view: NSView, matching match: (NSView) -> T?) -> T? {
            if let found = match(view) { return found }
            for child in view.subviews {
                if let found = subview(in: child, matching: match) { return found }
            }
            return nil
        }
        let text = try #require(subview(in: content) { $0 as? NSTextView })
        #expect(!text.isEditable && text.isSelectable)
        let range = (text.string as NSString).range(of: marker)
        try #require(range.location != NSNotFound)
        text.setSelectedRange(range)
        let useSelection = try #require(subview(in: content) { view -> NSButton? in
            guard let button = view as? NSButton, button.title == "Use as Selection" else { return nil }
            return button
        })
        useSelection.performClick(nil)
        try await waitUntil { shown.attachedSheet == nil && selection.text(in: shown) == marker }
        #expect(shown.attachedSheet == nil)
        #expect(selection.text(in: shown) == marker)
        #expect(surface.view.process.running)
    }

    private func startDaemon() throws -> (URL, LocalEngine, Process) {
        let root = URL(filePath: "/private/tmp").appending(path: "rwend-" + UUID().uuidString.prefix(12))
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: false,
                                                attributes: [.posixPermissions: 0o700])
        let binary = Bundle.main.bundleURL.appending(path: "Contents/Helpers/ruwac").path
        let engine = LocalEngine(binary: binary, runtime: root, stateFile: root.appending(path: "history.json"),
                                 pinnedSocket: root.appending(path: "control.sock").path)
        let server = engine.launch(["serve"])
        let daemon = Process()
        daemon.executableURL = URL(filePath: server.executable)
        daemon.arguments = ["ZDOTDIR=\(root.path)"] + server.arguments
        daemon.standardOutput = FileHandle.nullDevice
        daemon.standardError = FileHandle.nullDevice
        do { try daemon.run() }
        catch {
            try? FileManager.default.removeItem(at: root)
            throw error
        }
        return (root, engine, daemon)
    }

    private func terminalLaunch(_ tab: WorkspaceTab) -> TerminalLaunch? {
        if case .terminal(let launch) = tab.content { return launch }
        return nil
    }

    private func window() -> (NSWindow, TerminalMount) {
        let bounds = NSRect(x: 0, y: 0, width: 660, height: 340)
        let window = NSWindow(contentRect: bounds, styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        let mount = TerminalMount(frame: bounds)
        window.contentView = mount
        return (window, mount)
    }

    private func displayedText(_ surface: TerminalSurface) -> String {
        let terminal = surface.view.getTerminal()
        return (0..<terminal.rows).map { row in
            String((0..<terminal.cols).map { terminal.getCharacter(col: $0, row: row) ?? " " })
        }.joined(separator: "\n")
    }

    private func waitUntil(_ ready: () -> Bool) async throws {
        let limit = ContinuousClock.now + .seconds(8)
        while !ready() {
            guard ContinuousClock.now < limit else { throw POSIXError(.ETIMEDOUT) }
            try await Task.sleep(for: .milliseconds(30))
        }
    }
}
