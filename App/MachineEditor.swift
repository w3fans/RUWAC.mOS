import SwiftUI

struct MachineEditor: View {
    @Environment(\.dismiss) private var dismiss
    @State private var machine: Machine
    @State private var details: MachineDetails
    @State private var tags: String
    @State private var issue: String?
    @State private var sshPassword = ""
    @State private var forgetSSHPassword = false
    @State private var keyCheck: Machine?
    @State private var keyResult: SSHKeyAccess.Result?
    private let originalRDP: RDPPreferences
    private let originalMachine: Machine
    private let originalCredentialMachine: Machine
    private let resolve: (Machine) -> Machine
    let save: (Machine, Bool, Machine?) throws -> Void
    let copyMachine: ((Machine) -> Void)?

    init(machine: Machine, resolve: @escaping (Machine) -> Machine = { $0 }, copyMachine: ((Machine) -> Void)? = nil,
         save: @escaping (Machine, Bool, Machine?) throws -> Void) {
        _machine = State(initialValue: machine)
        _details = State(initialValue: machine.profile)
        _tags = State(initialValue: machine.profile.tags.joined(separator: ", "))
        originalRDP = machine.profile.rdp
        originalMachine = machine
        var ownCredential = machine
        ownCredential.details?.inheritance?.sshCredential = false
        originalCredentialMachine = resolve(ownCredential)
        self.resolve = resolve
        self.save = save
        self.copyMachine = copyMachine
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            Text(machine.name.isEmpty ? "New Machine" : "Edit Machine").font(.title2.bold()).padding(16)
            Divider()
            Form {
                Section("Machine") {
                    TextField("Name", text: $machine.name)
                    TextField("Group", text: $details.group, prompt: Text("Team / Lab"))
                    TextField("Tags", text: $tags, prompt: Text("Comma-separated"))
                    Picker("Connection", selection: $details.connection) {
                        ForEach(MachineConnection.allCases) { Text($0.rawValue).tag($0) }
                    }
                    Toggle("Favorite", isOn: $details.favorite)
                    if !details.group.isEmpty {
                        Toggle("Fill empty connection fields from network groups", isOn: inherited(\.connection))
                        if details.connection.usesRDP {
                            Toggle("Use group display and clipboard policy", isOn: inherited(\.presentation))
                        }
                        if details.inheritance?.connection == true {
                            if details.connection.usesSSH {
                                Toggle("Use the group’s saved SSH password", isOn: inherited(\.sshCredential))
                            }
                            if details.connection.usesRDP {
                                Toggle("Use the group’s saved RDP password", isOn: inherited(\.rdpCredential))
                            }
                        }
                        TextField("Network label", text: optionalGroupField(\.network), prompt: Text("Group default"))
                        TextField("Gateway", text: optionalGroupField(\.gateway), prompt: Text("Group default"))
                    }
                }
                if details.connection.usesSSH {
                    ssh
                    agents
                }
                if details.connection.usesRDP { rdp }
            }
            .formStyle(.grouped)
            Divider()
            if let issue { Text(issue).foregroundStyle(.red).padding([.top, .horizontal], 12) }
            HStack {
                Spacer()
                Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction)
                Button("Save & Connect") { commit(connect: true) }
                Button("Save") { commit(connect: false) }.keyboardShortcut(.defaultAction)
                if let copyMachine {
                    Button("Copy Machine") { copyMachine(originalMachine.copyForEditing()) }
                }
            }
            .padding(14)
        }
        .frame(width: 600, height: 590)
        .task(id: keyCheck) {
            guard let keyCheck else { return }
            if let result = try? await SSHKeyAccess().check(keyCheck), !Task.isCancelled {
                keyResult = result
                self.keyCheck = nil
            }
        }
        .onChange(of: sshDraft) { _, _ in
            keyCheck = nil
            keyResult = nil
        }
    }

    private var sshDraft: Machine {
        var draft = machine
        draft.host = draft.host.trimmingCharacters(in: .whitespacesAndNewlines)
        draft.details = details
        return resolve(draft)
    }

    private var usesGroupCredentials: Bool {
        !details.group.isEmpty && details.inheritance?.connection == true && details.inheritance?.sshCredential == true
    }

    private func inherited(_ key: WritableKeyPath<MachineGroup.Inheritance, Bool>) -> Binding<Bool> {
        Binding {
            details.inheritance?[keyPath: key] ?? false
        } set: { value in
            var settings = details.inheritance ?? MachineGroup.Inheritance()
            settings[keyPath: key] = value
            if !settings.connection {
                settings.sshCredential = false
                settings.rdpCredential = false
            }
            details.inheritance = settings == MachineGroup.Inheritance() ? nil : settings
        }
    }

    private func optionalGroupField(_ key: WritableKeyPath<MachineDetails, String?>) -> Binding<String> {
        Binding { details[keyPath: key] ?? "" }
            set: { details[keyPath: key] = $0.isEmpty ? nil : $0 }
    }

    private var ssh: some View {
        Section("SSH") {
            TextField("Host or OpenSSH alias", text: $machine.host)
            TextField("Username", text: $machine.user, prompt: Text("OpenSSH default"))
            TextField("Port", value: $machine.port, format: .number.grouping(.never), prompt: Text("22"))
            if !usesGroupCredentials {
                Toggle("Use an SSH password from Keychain", isOn: Binding {
                    details.ssh.savedPassword == true
                } set: { details.ssh.savedPassword = $0 })
                if details.ssh.savedPassword == true {
                    SecureField("Set or replace SSH password", text: $sshPassword)
                }
                if originalMachine.profile.ssh.savedPassword == true {
                    Button(forgetSSHPassword ? "Password will be removed when saved" : "Forget SSH Password…") {
                        forgetSSHPassword = true
                        details.ssh.savedPassword = false
                        sshPassword = ""
                    }
                }
            }
            DisclosureGroup("Advanced SSH") {
                TextField("Identity file", text: $details.ssh.identityFile, prompt: Text("OpenSSH default"))
                if !details.ssh.identityFile.isEmpty, details.ssh.savedPassword != true {
                    Toggle("Save identity passphrase in Keychain", isOn: Binding {
                        details.ssh.saveIdentityPassphrase == true
                    } set: { details.ssh.saveIdentityPassphrase = $0 })
                }
                TextField("Known hosts file", text: $details.ssh.knownHostsFile, prompt: Text("OpenSSH default"))
                TextField("Jump host alias", text: $details.ssh.jumpHost)
                TextField("Startup command", text: $details.ssh.startupCommand)
                TextField("RUWAC executable", text: $machine.executable)
            }
            HStack {
                Button("Check Key Login") {
                    keyResult = nil
                    keyCheck = sshDraft
                }
                .disabled(keyCheck != nil || sshDraft.host.isEmpty)
                if keyCheck != nil { ProgressView().controlSize(.small) }
                if let keyResult { Text(verbatim: keyResult.message).font(.caption).foregroundStyle(.secondary) }
            }
            Text("The SSH terminal supports interactive authentication. Background tools use your OpenSSH configuration and verified host keys.")
                .font(.caption).foregroundStyle(.secondary)
        }
    }

    private var agents: some View {
        Section("Remote Terminals and Agents") {
            ForEach(RemoteAgent.allCases) { agent in
                Toggle(agent.title, isOn: Binding {
                    details.agents.enabled.contains(agent)
                } set: { enabled in
                    if enabled { details.agents.enabled.insert(agent) } else { details.agents.enabled.remove(agent) }
                })
                if details.agents.enabled.contains(agent) {
                    TextField("\(agent.title) command", text: Binding {
                        details.agents.commands[agent] ?? ""
                    } set: { details.agents.commands[agent] = $0 }, prompt: Text(agent.defaultCommand))
                }
            }
            if !details.agents.enabled.isEmpty {
                Picker("Session backend", selection: $details.agents.backend) {
                    ForEach(AgentBackend.allCases) { Text($0.rawValue).tag($0) }
                }
                if details.agents.backend == .ruwac {
                    TextField("Shared session name", text: $details.agents.sharedSession, prompt: Text("Separate sessions"))
                    Toggle("Check for RUWAC updates before agent launch", isOn: Binding {
                        details.agents.updateRemoteRUWAC == true
                    } set: { details.agents.updateRemoteRUWAC = $0 })
                    Text("This can install or update the remote Linux CLI and may prompt for sudo in the terminal.")
                        .font(.caption).foregroundStyle(.secondary)
                }
                Toggle("Automatically install missing agents on launch", isOn: $details.agents.installMissing)
                Text("Installs the selected provider for the remote user when a new process needs it. Sign in in the provider’s terminal. Keep credentials out of command fields.")
                    .font(.caption).foregroundStyle(.secondary)
            }
        }
    }

    private var rdp: some View {
        Section("Remote Desktop") {
            TextField("Host", text: $details.rdp.host)
            TextField("Port", value: $details.rdp.port, format: .number.grouping(.never), prompt: Text("3389"))
            TextField("Service username", text: $details.rdp.username)
            TextField("Domain", text: $details.rdp.domain)
            Picker("Server type", selection: Binding {
                details.rdp.serverMode
            } set: { details.rdp.server = $0 }) {
                ForEach(RDPPreferences.ServerMode.allCases) { Text($0.title).tag($0) }
            }
            Picker("Display", selection: $details.rdp.display) {
                ForEach(RDPPreferences.Display.allCases) { Text($0.title).tag($0) }
            }
            Toggle("Start fullscreen", isOn: $details.rdp.fullscreen)
            Picker("Clipboard", selection: Binding {
                details.rdp.sharing
            } set: { details.rdp.clipboardPolicy = $0 }) {
                ForEach(RDPPreferences.ClipboardPolicy.allCases) { Text($0.title).tag($0) }
            }
            Toggle("Reconnect after network interruptions", isOn: $details.rdp.reconnect)
            DisclosureGroup("Linux Mouse Selection") {
                Toggle("Share mouse selections with this Linux desktop", isOn: Binding {
                    details.rdp.selectionRoute != nil
                } set: { enabled in
                    details.rdp.selectionRoute = enabled ? .init(username: machine.user) : nil
                })
                if details.rdp.selectionRoute != nil {
                    TextField("Linux SSH username", text: selectionField(\.username, default: ""))
                    TextField("Linux SSH port", value: selectionField(\.port, default: nil), format: .number.grouping(.never))
                    TextField("Wayland display", text: selectionField(\.display, default: "wayland-0"))
                    Toggle("Middle-click pastes a RUWAC selection", isOn: selectionField(\.paste, default: true))
                    Text("Uses verified OpenSSH key authentication and follows the clipboard direction selected above.")
                        .font(.caption).foregroundStyle(.secondary)
                }
            }
            if details.rdp.serverMode == .gnomeRemoteLogin {
                DisclosureGroup("GNOME Sign-In") {
                    Toggle("Assist with GNOME sign-in", isOn: Binding {
                        details.rdp.assistsGNOMELogin
                    } set: { details.rdp.gnomeAutoLogin = $0 })
                    if details.rdp.assistsGNOMELogin {
                        TextField("Linux username", text: Binding {
                            details.rdp.gnomeUsername ?? ""
                        } set: { details.rdp.gnomeUsername = $0 })
                        Text("Uses a separate Linux password after the verified GNOME service hands off the connection to its greeter.")
                            .font(.caption).foregroundStyle(.secondary)
                    }
                }
            }
            Text("RUWAC checks the server certificate before sending credentials. You can save the service password in Keychain when you connect.")
                .font(.caption).foregroundStyle(.secondary)
        }
    }

    private func selectionField<Value>(_ key: WritableKeyPath<RDPPreferences.SelectionRoute, Value>, default fallback: Value) -> Binding<Value> {
        Binding { details.rdp.selectionRoute?[keyPath: key] ?? fallback }
            set: { details.rdp.selectionRoute?[keyPath: key] = $0 }
    }

    private func commit(connect: Bool) {
        details.tags = tags.split(separator: ",").map {
            $0.trimmingCharacters(in: .whitespacesAndNewlines)
        }.filter { !$0.isEmpty }
        details.group = details.group.trimmingCharacters(in: .whitespacesAndNewlines)
        if details.group.isEmpty { details.inheritance = nil }
        machine.name = machine.name.trimmingCharacters(in: .whitespacesAndNewlines)
        machine.host = machine.host.trimmingCharacters(in: .whitespacesAndNewlines)
        details.rdp.host = details.rdp.host.trimmingCharacters(in: .whitespacesAndNewlines)
        if originalRDP.host != details.rdp.host || originalRDP.port != details.rdp.port {
            details.rdp.trust = nil
            details.rdp.useSystemTrust = nil
        }
        machine.details = details
        do {
            try machine.validate()
            if details.connection.usesSSH, details.ssh.savedPassword == true, !usesGroupCredentials {
                let effective = resolve(machine)
                if !sshPassword.isEmpty {
                    try SSHCredentials.save(sshPassword, for: effective)
                } else if try !SSHCredentials.passwordExists(for: effective) {
                    throw DesktopError.failed("Set an SSH password for this endpoint or use OpenSSH key authentication.")
                }
            }
            if forgetSSHPassword { try SSHCredentials.forget(originalCredentialMachine) }
            try save(machine, connect, forgetSSHPassword ? originalCredentialMachine : nil)
        } catch { issue = error.localizedDescription }
    }
}
