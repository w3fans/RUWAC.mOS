import AppKit
import Foundation
import SwiftTerm
import Testing
@testable import RUWAC

@MainActor
struct AgentsAndAppearanceTests {
    @Test func filtersHostsAndBindsPreviousAgentSessionsToTheOriginalEngine() throws {
        let machine = Machine(name: "Agent fixture", host: "fixture.example",
                              details: MachineDetails(agents: AgentPreferences(enabled: [.codex, .kimi])))
        let disabled = Machine(name: "SSH fixture", host: "shell.example")
        var desktop = machine
        desktop.id = UUID()
        desktop.details?.connection = .remoteDesktop
        #expect(WorkspaceAgents.hosts([machine, disabled, desktop]).map(\.id) == [machine.id])

        let suite = "RUWACAgentsTest.\(UUID())"
        let preferences = try #require(UserDefaults(suiteName: suite))
        defer { preferences.removePersistentDomain(forName: suite) }
        let history = AgentSessionHistory(preferences: preferences)
        let id = "session_" + String(repeating: "a", count: 32)
        let socket = "/tmp/fixture-agent/engine-0.4.92m7.sock"
        let otherSocket = "/tmp/fixture-agent/control.sock"
        let entry = AgentSessionHistory.Entry(session: id, socket: socket, recipe: .agent(machine.id, .codex))
        history.remember(entry)
        history.remember(entry)
        history.remember(.init(session: id, socket: otherSocket, recipe: .ssh(machine.id)))
        let resumed = DesktopSession(sessionID: id, name: "Renamed session", engine: nil, socket: socket,
                                     sizePolicy: nil, dormant: true)
        let decoy = DesktopSession(sessionID: id, name: "Agent fixture · Codex", engine: nil, socket: otherSocket,
                                   sizePolicy: nil)
        let reopened = AgentSessionHistory(preferences: preferences)
            .rows([decoy, resumed], defaultSocket: otherSocket, machines: [machine])
        #expect(reopened.map(\.entry) == [entry])
        #expect(reopened.map(\.session) == [resumed])
        #expect(history.rows([decoy], defaultSocket: socket, machines: [machine]).first?.session == nil)
        #expect(history.rows([resumed, resumed], defaultSocket: otherSocket, machines: [machine]).first?.session == nil)
    }

    @Test func keepsUnavailableSavedAgentSessionsVisible() throws {
        let suite = "RUWACAgentsUnavailableTest.\(UUID())"
        let preferences = try #require(UserDefaults(suiteName: suite))
        defer { preferences.removePersistentDomain(forName: suite) }
        let history = AgentSessionHistory(preferences: preferences)
        let machine = Machine(name: "Build Fixture", host: "build.example")
        let currentID = "session_" + String(repeating: "a", count: 32)
        let missingID = "session_" + String(repeating: "b", count: 32)
        let socket = "/tmp/fixture-agent/control.sock"
        let live = AgentSessionHistory.Entry(session: currentID, socket: socket, recipe: .agent(machine.id, .codex))
        let missing = AgentSessionHistory.Entry(session: missingID, socket: socket, recipe: .agent(machine.id, .claude))
        history.remember(live)
        history.remember(missing)
        let catalog = DesktopSession(sessionID: currentID, name: "Current Build", engine: nil, socket: nil, sizePolicy: nil)
        let rows = history.rows([catalog], defaultSocket: socket, machines: [machine])
        #expect(rows.map(\.entry) == [live, missing])
        #expect(rows.map(\.session) == [catalog, nil])
        #expect(rows.filter { $0.includes(" codex ") }.map(\.entry) == [live])
        #expect(rows.filter { $0.includes("build fixture") }.map(\.entry) == [live, missing])
        #expect(rows.filter { $0.includes("claude code") }.map(\.entry) == [missing])
        #expect(rows.filter { $0.includes("Current Build") }.map(\.entry) == [live])
        let unavailable = history.rows([], defaultSocket: nil, machines: [machine])
        #expect(Set(unavailable.map(\.id)) == Set([live.id, missing.id]))
        #expect(unavailable.allSatisfy { $0.session == nil })
        #expect(history.rows([catalog], defaultSocket: nil, machines: [machine]).allSatisfy { $0.session == nil })
    }

    @Test func appearanceUpdatesTheLiveTerminalWithoutStartingAnotherProcess() async throws {
        let surface = TerminalSurface(launch: TerminalLaunch(executable: "/bin/sh", arguments: [
            "-c", "printf 'RUWAC appearance fixture'; exec /bin/sleep 30"
        ]))
        let frame = CGRect(x: 0, y: 0, width: 680, height: 380)
        let mount = TerminalMount(frame: frame)
        mount.attach(surface, owned: false)
        defer { mount.detach(); surface.close() }
        let view = surface.view
        let terminal = view.getTerminal()
        let deadline = ContinuousClock.now + .seconds(5)
        while !String(decoding: terminal.getBufferAsData(), as: UTF8.self).contains("RUWAC appearance fixture") {
            guard ContinuousClock.now < deadline else { throw DesktopError.timeout }
            try await Task.sleep(for: .milliseconds(25))
        }
        let originalForeground = view.nativeForegroundColor
        let originalBackground = view.nativeBackgroundColor
        let process = try #require(view.process)
        view.applyAppearance(family: "Unavailable fixture", size: 16, spacing: 100, palette: .paper, vivid: true)
        let initialRows = terminal.getDims().rows
        let paper = try #require(TerminalAppearance.Palette.paper.colors(vivid: true))
        #expect(view.font.pointSize == 16 && view.font.isFixedPitch)
        #expect(view.nativeForegroundColor == paper.foreground && view.nativeBackgroundColor == paper.background)
        #expect(paper.ansi.count == 16)
        view.applyAppearance(family: "", size: 16, spacing: 145, palette: .fjord, vivid: false)
        #expect(view.lineSpacing == 1.45 && terminal.getDims().rows < initialRows)
        #expect(view.getTerminal() === terminal && view.process === process && process.running)
        #expect(String(decoding: terminal.getBufferAsData(), as: UTF8.self).contains("RUWAC appearance fixture"))
        view.applyAppearance(family: "", size: 0, spacing: 0, palette: .standard, vivid: true)
        #expect(view.lineSpacing == 1 && view.nativeBackgroundColor == originalBackground)
        #expect(view.nativeForegroundColor == originalForeground && process.running)
    }
}
