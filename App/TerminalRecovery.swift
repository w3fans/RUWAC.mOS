import SwiftUI

enum TerminalRecipe: Codable, Hashable {
    case local
    case ssh(UUID)
    case agent(UUID, RemoteAgent)

    var isRemote: Bool { self != .local }

    var machineID: UUID? {
        switch self {
        case .local: nil
        case .ssh(let id), .agent(let id, _): id
        }
    }

    func launch(using machines: [Machine]) throws -> TerminalLaunch {
        switch self {
        case .local:
            Self.localShell
        case .ssh(let id):
            try .ssh(to: machine(id, in: machines))
        case .agent(let id, let provider):
            try .agent(provider, on: machine(id, in: machines), scripts: .bundled)
        }
    }

    static let localShell = TerminalLaunch(executable: "/bin/zsh", arguments: ["-il"])

    static func localSessionName() -> String {
        "Local \(UUID().uuidString.prefix(8))"
    }

    private func machine(_ id: UUID, in machines: [Machine]) throws -> Machine {
        guard let machine = machines.first(where: { $0.id == id && !$0.isLocal && !$0.isExample }) else {
            throw DesktopError.failed("The original machine is no longer in the Machines library.")
        }
        return machine
    }
}

enum EndedTerminalAction: Equatable {
    case recreate, new, replace
}

@MainActor
extension WorkspaceTab {
    var canRecreateTerminal: Bool {
        if case .daemonTerminal = content { return true }
        if case .sshTerminal = content { return true }
        return restoredLaunch != nil || terminalRecipe == .local
    }

    var remoteTerminal: Bool {
        if case .daemonTerminal(let launch, _) = content { return launch.isSSH }
        if case .sshTerminal = content { return true }
        return terminalRecipe?.isRemote == true
    }

    func recoverTerminal(_ action: EndedTerminalAction, openEngine: () throws -> LocalEngine = { try .open() }) async {
        guard !state.recoveringTerminal else { return }
        if action == .recreate, case .sshTerminal(let launch, let machine, _) = content {
            guard let inventory, state.sshConnection == nil || state.terminalEnded else { return }
            // A disconnected tab can outlive an edit to the machine or its group.
            let machines = inventory.machineStore.effectiveMachines()
            guard (try? TerminalRecipe.ssh(machine).launch(using: machines)) == launch else {
                state.recoveryIssue = "The saved SSH connection changed or is unavailable. Open it again from Machines."
                return
            }
            state.connectSSH()
            return
        }
        guard inventory != nil, state.terminalEnded else { return }
        state.recoveringTerminal = true
        state.recoveryIssue = nil
        defer { state.recoveringTerminal = false }
        do {
            let name: String
            let command: TerminalLaunch
            switch (action, content) {
            case (.recreate, .daemonTerminal(let original, let originalName)):
                name = originalName
                command = original
            case (.recreate, _):
                if let restoredLaunch {
                    name = terminalRecipe == .local ? TerminalRecipe.localSessionName() : title
                    command = try restoredLaunch()
                } else if terminalRecipe == .local {
                    name = TerminalRecipe.localSessionName()
                    command = TerminalRecipe.localShell
                } else {
                    return
                }
            default:
                name = TerminalRecipe.localSessionName()
                command = TerminalRecipe.localShell
            }

            let created = try await openEngine().create(name: name, command: command, keepEnded: true)
            // A window move can finish while the engine is creating the session.
            // If the source closed, the new session remains available in Sessions.
            guard let inventory else { return }
            if action == .recreate {
                state.useTerminal(created)
            } else {
                let tab = WorkspaceTab(title: "Terminal", icon: "terminal", content: .terminal(created.launch),
                                       session: created.session, sessionSocket: created.socket, terminalRecipe: .local)
                if action == .replace {
                    inventory.replaceEndedView(self, with: tab)
                } else {
                    inventory.adopt(tab)
                    inventory.selected = tab.id
                }
            }
        } catch {
            state.recoveryIssue = error.localizedDescription
        }
    }
}

struct EndedTerminalActions: View {
    let state: WorkspacePaneState
    let canRecreate: Bool
    let recovery: (EndedTerminalAction) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Divider()
            ViewThatFits(in: .horizontal) {
                HStack {
                    Label("Session Ended", systemImage: "terminal")
                    Spacer(minLength: 8)
                    actions
                }
                VStack(alignment: .leading, spacing: 6) {
                    Label("Session Ended", systemImage: "terminal")
                    actions
                }
            }
            .padding(.horizontal, 10)
            if let issue = state.recoveryIssue {
                Text(issue).font(.caption).foregroundStyle(.secondary).textSelection(.enabled)
                    .padding(.horizontal, 10)
            }
        }
        .padding(.bottom, 8)
        .background(.bar)
    }

    private var actions: some View {
        HStack(spacing: 6) {
            if state.recoveringTerminal { ProgressView().controlSize(.small) }
            if canRecreate {
                Button("Recreate") { recovery(.recreate) }
            }
            Button("New Terminal") { recovery(.new) }
            Button("New & Close") { recovery(.replace) }
        }
        .controlSize(.small)
        .disabled(state.recoveringTerminal)
    }
}
