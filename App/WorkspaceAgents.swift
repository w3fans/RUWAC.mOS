import SwiftUI

@MainActor
struct AgentSessionHistory {
    static let key = "mac-agent-sessions-v1"
    var preferences = UserDefaults.standard

    struct Entry: Codable, Equatable {
        let session: String
        let socket: String
        let recipe: TerminalRecipe

        var id: String { "\(socket)\u{0}\(session)" }
    }

    struct Row: Identifiable, Equatable {
        let entry: Entry
        let session: DesktopSession?
        let provider: RemoteAgent
        let machineName: String?

        var id: String { entry.id }
        var title: String { session?.name ?? [machineName, provider.title].compactMap { $0 }.joined(separator: " · ") }

        func includes(_ query: String) -> Bool {
            let query = query.trimmingCharacters(in: .whitespacesAndNewlines)
            return query.isEmpty || [title, provider.title, machineName].compactMap { $0 }.contains {
                $0.localizedCaseInsensitiveContains(query)
            }
        }
    }

    func remember(_ entry: Entry) {
        guard case .agent = entry.recipe,
              (try? DesktopClient.requireID(entry.session, kind: "session")) != nil,
              (try? DesktopClient.requireSocketPath(entry.socket)) != nil else { return }
        let recent = [entry] + entries.filter { $0.id != entry.id }
        if let data = try? JSONEncoder().encode(Array(recent.prefix(256))) {
            preferences.set(data, forKey: Self.key)
        }
    }

    func rows(_ sessions: [DesktopSession], defaultSocket: String?, machines: [Machine]) -> [Row] {
        let byRoute = Dictionary(grouping: sessions) { "\($0.socket ?? defaultSocket ?? "")\u{0}\($0.sessionID)" }
        let rows = entries.compactMap { entry -> Row? in
            guard case .agent(let machineID, let provider) = entry.recipe else { return nil }
            let matches = byRoute[entry.id] ?? []
            return Row(entry: entry, session: matches.count == 1 ? matches.first : nil,
                       provider: provider, machineName: machines.first { $0.id == machineID }?.name)
        }
        return rows.filter { $0.session != nil } + rows.filter { $0.session == nil }
    }

    private var entries: [Entry] {
        guard let data = preferences.data(forKey: Self.key) else { return [] }
        return (try? JSONDecoder().decode([Entry].self, from: data)) ?? []
    }
}

struct WorkspaceAgents: View {
    @Environment(\.dismiss) private var dismiss
    @State private var sessions: [DesktopSession] = []
    @State private var query = ""
    @State private var loading = true
    @State private var issue: String?
    let machines: [Machine]
    let history: AgentSessionHistory
    let open: (AgentSessionHistory.Entry, DesktopSession, LocalEngine) -> Void
    let launch: (RemoteAgent, Machine) -> Void
    let addMachine: () -> Void
    let manageMachines: () -> Void
    @State private var engine: LocalEngine?

    static func hosts(_ machines: [Machine]) -> [Machine] {
        machines.filter {
            !$0.profile.agents.enabled.isEmpty && (try? $0.sshArguments()) != nil
        }.sorted {
            if $0.profile.favorite != $1.profile.favorite { return $0.profile.favorite }
            return $0.name.localizedStandardCompare($1.name) == .orderedAscending
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("Agents").font(.title2.bold())
            List {
                Section("Agent Sessions") {
                    let rows = history.rows(sessions, defaultSocket: engine?.socket, machines: machines)
                    let visible = rows.filter { $0.includes(query) }
                    if loading {
                        ProgressView().controlSize(.small).accessibilityLabel("Loading agent sessions")
                    } else if let issue {
                        Text(issue).foregroundStyle(.secondary)
                    }
                    if rows.isEmpty {
                        if !loading { Text("No saved agent sessions").foregroundStyle(.secondary) }
                    } else {
                        TextField("Find saved session", text: $query)
                        if visible.isEmpty { Text("No matching sessions").foregroundStyle(.secondary) }
                        ForEach(visible) { row in
                            Button {
                                if let session = row.session, let engine { open(row.entry, session, engine) }
                            } label: {
                                VStack(alignment: .leading) {
                                    Label(row.title, systemImage: row.session?.isDormant == true ? "clock" : "terminal")
                                    if row.session == nil {
                                        Text("Saved terminal unavailable").font(.caption).foregroundStyle(.secondary)
                                    }
                                }
                            }
                            .buttonStyle(.borderless)
                            .disabled(row.session == nil || engine == nil)
                        }
                    }
                }
                Section("Saved Agent Hosts") {
                    let hosts = Self.hosts(machines)
                    if hosts.isEmpty { Text("Enable a provider on a machine with SSH access.").foregroundStyle(.secondary) }
                    ForEach(hosts) { machine in
                        LabeledContent(machine.name) {
                            HStack {
                                ForEach(RemoteAgent.allCases.filter(machine.profile.agents.enabled.contains)) { agent in
                                    Button(agent.title) { launch(agent, machine) }.buttonStyle(.borderless)
                                }
                            }
                        }
                    }
                }
            }
            HStack {
                Button("Add Agent Machine…", action: addMachine)
                Button("Manage Machines…", action: manageMachines)
                Spacer()
                Button("Done") { dismiss() }.keyboardShortcut(.cancelAction)
            }
        }
        .padding(16)
        .frame(width: 520, height: 420)
        .task {
            do {
                let local = try LocalEngine.open()
                let catalog = try await local.sessionCatalog()
                try Task.checkCancellation()
                engine = local
                sessions = catalog.sessions
            } catch where !Task.isCancelled {
                issue = error.localizedDescription
            } catch {}
            loading = false
        }
    }
}
