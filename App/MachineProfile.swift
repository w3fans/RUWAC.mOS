import Darwin
import Foundation

enum MachineConnection: String, Codable, CaseIterable, Identifiable, Sendable {
    case ssh = "SSH"
    case remoteDesktop = "Remote Desktop"
    case both = "SSH and Remote Desktop"

    var id: Self { self }
    var usesSSH: Bool { self != .remoteDesktop }
    var usesRDP: Bool { self != .ssh }
}

enum RemoteAgent: String, Codable, CaseIterable, Identifiable, Sendable {
    case codex, claude, kimi

    var id: Self { self }
    var title: String {
        switch self {
        case .codex: "Codex"
        case .claude: "Claude Code"
        case .kimi: "Kimi"
        }
    }
    var defaultCommand: String {
        switch self {
        case .codex: "codex resume --all"
        case .claude: "claude --resume"
        case .kimi: "kimi --session"
        }
    }
}

enum AgentBackend: String, Codable, CaseIterable, Identifiable, Sendable {
    case ruwac = "RUWAC"
    case screen = "GNU Screen"
    case tmux
    case direct = "Direct"

    var id: Self { self }
}

struct AgentPreferences: Codable, Hashable, Sendable {
    var enabled: Set<RemoteAgent> = []
    var commands: [RemoteAgent: String] = [:]
    var backend: AgentBackend = .ruwac
    var installMissing = false
    var updateRemoteRUWAC: Bool?
    var sharedSession = ""

    func command(for agent: RemoteAgent) -> String {
        commands[agent].flatMap { $0.isEmpty ? nil : $0 } ?? agent.defaultCommand
    }

    func validate() throws {
        guard sharedSession.isEmpty || Machine.syntax(sharedSession, #"\A[A-Za-z0-9][A-Za-z0-9_.-]{0,63}\z"#) else {
            throw DesktopError.failed("Use up to 64 letters, digits, dots, underscores or hyphens for a shared agent session.")
        }
        guard commands.values.allSatisfy({ Machine.singleLine($0, limit: 1_024) }) else {
            throw DesktopError.failed("Agent commands must be a single line of at most 1,024 bytes.")
        }
    }
}

struct SSHPreferences: Codable, Hashable, Sendable {
    var identityFile = ""
    var knownHostsFile = ""
    var jumpHost = ""
    var startupCommand = ""
    var savedPassword: Bool?
    var saveIdentityPassphrase: Bool?

    func validate() throws {
        for path in [identityFile, knownHostsFile] where !path.isEmpty {
            guard path.hasPrefix("/") || path.hasPrefix("~/"), Machine.singleLine(path, limit: 1_024) else {
                throw DesktopError.failed("Enter an absolute path or a path beginning with ~/ for SSH key and known hosts files.")
            }
        }
        guard jumpHost.isEmpty || Machine.syntax(jumpHost, #"\A[A-Za-z0-9_][A-Za-z0-9_.-]{0,252}\z"#) else {
            throw DesktopError.failed("Enter the name of a jump host in your OpenSSH configuration.")
        }
        guard Machine.singleLine(startupCommand, limit: 1_024) else {
            throw DesktopError.failed("The SSH startup command must be a single line of at most 1,024 bytes.")
        }
    }

    func arguments() -> [String] {
        var options: [String] = []
        if !identityFile.isEmpty {
            options += ["-i", NSString(string: identityFile).expandingTildeInPath, "-o", "IdentitiesOnly=yes"]
            if saveIdentityPassphrase == true, savedPassword != true {
                options += ["-o", "UseKeychain=yes"]
            }
        }
        if !knownHostsFile.isEmpty {
            let path = NSString(string: knownHostsFile).expandingTildeInPath
            let escaped = path.replacingOccurrences(of: "\\", with: "\\\\").replacingOccurrences(of: "\"", with: "\\\"")
            options += ["-o", "UserKnownHostsFile=\"\(escaped)\""]
        }
        if !jumpHost.isEmpty { options += ["-J", jumpHost] }
        return options
    }
}

struct RDPPreferences: Codable, Hashable, Sendable {
    enum ServerMode: String, Codable, CaseIterable, Identifiable, Sendable {
        case standard = "rdp"
        case gnomeRemoteLogin = "gnome-remote-login"
        case gnomeDesktopSharing = "gnome-desktop-sharing"

        var id: Self { self }

        var title: String {
            switch self {
            case .standard: "Standard RDP"
            case .gnomeRemoteLogin: "GNOME Remote Login"
            case .gnomeDesktopSharing: "GNOME Desktop Sharing"
            }
        }
    }

    struct GNOMEEndpoint: Hashable, Sendable {
        let host: String
        let port: Int
    }

    struct SelectionRoute: Codable, Hashable, Sendable {
        var username = ""
        var port: Int?
        var display = "wayland-0"
        var paste = true

        func validate() throws {
            guard Machine.syntax(username, #"\A[A-Za-z0-9_][A-Za-z0-9_-]{0,63}\z"#),
                  port.map((1...65_535).contains) ?? true,
                  Machine.syntax(display, #"\Awayland-[0-9]{1,3}\z"#) else {
                throw DesktopError.failed("Enter the Linux desktop’s SSH username, optional port, and exact Wayland display.")
            }
        }
    }
    enum Display: String, Codable, CaseIterable, Identifiable, Sendable {
        case dynamic = "Dynamic"
        case fit = "Fit"
        case native = "Native"
        case stretch = "Stretch"
        var id: Self { self }
        var title: String { self == .fit ? "Fit to Window" : rawValue }
    }

    enum ClipboardPolicy: String, Codable, CaseIterable, Identifiable, Sendable {
        case off, manual, send, receive, bidirectional

        var id: Self { self }
        var title: String {
            switch self {
            case .off: "Off"
            case .manual: "Manual"
            case .send: "Send to Remote"
            case .receive: "Receive from Remote"
            case .bidirectional: "Bidirectional"
            }
        }

        var sendsAutomatically: Bool { self == .send || self == .bidirectional }
        var receivesAutomatically: Bool { self == .receive || self == .bidirectional }
    }

    var host = ""
    var port: Int?
    var username = ""
    var domain = ""
    var display: Display = .fit
    var fullscreen = false
    var clipboard = false
    var clipboardPolicy: ClipboardPolicy?
    var reconnect = true

    var sharing: ClipboardPolicy { clipboardPolicy ?? (clipboard ? .bidirectional : .off) }
    var trust: String?
    var useSystemTrust: Bool?
    var server: ServerMode?
    var gnomeUsername: String?
    var gnomeAutoLogin: Bool?
    var selectionRoute: SelectionRoute?

    var serverMode: ServerMode { server ?? (gnomeAutoLogin == true ? .gnomeRemoteLogin : .standard) }
    var assistsGNOMELogin: Bool { serverMode == .gnomeRemoteLogin && gnomeAutoLogin == true }

    var gnomeEndpoint: GNOMEEndpoint? {
        guard serverMode != .standard else { return nil }
        return GNOMEEndpoint(host: host.lowercased(), port: port ?? 3389)
    }

    func validate() throws {
        guard Machine.validHost(host), port.map((1...65_535).contains) ?? true,
              Machine.singleLine(username, limit: 255), Machine.singleLine(domain, limit: 255),
              trust.map({ Machine.singleLine($0, limit: 1_024) }) ?? true,
              gnomeUsername.map({ Machine.singleLine($0, limit: 255) }) ?? true else {
            throw DesktopError.failed("Enter a valid Remote Desktop host, port and account.")
        }
        try selectionRoute?.validate()
    }

    func connectionFile() throws -> String {
        try validate()
        let address = host.contains(":") ? "[\(host)]" : host
        var settings = [
            "full address:s:\(address):\(port ?? 3389)",
            "authentication level:i:1",
            "enablecredsspsupport:i:1",
            "prompt for credentials:i:1",
            "screen mode id:i:\(fullscreen ? 2 : 1)",
            "dynamic resolution:i:\(display == .dynamic ? 1 : 0)",
            "smart sizing:i:\(display == .fit ? 1 : 0)",
            "redirectclipboard:i:\(sharing == .bidirectional ? 1 : 0)",
        ]
        if !username.isEmpty { settings.append("username:s:\(username)") }
        if !domain.isEmpty { settings.append("domain:s:\(domain)") }
        return settings.joined(separator: "\r\n") + "\r\n"
    }
}

struct MachineDetails: Codable, Hashable, Sendable {
    var connection = MachineConnection.ssh
    var group = ""
    var inheritance: MachineGroup.Inheritance?
    var network: String?
    var gateway: String?
    var tags: [String] = []
    var favorite = false
    var lastUsed: Date?
    var lastSSHUsed: Date?
    var ssh = SSHPreferences()
    var rdp = RDPPreferences()
    var agents = AgentPreferences()
}

struct Machine: Identifiable, Codable, Hashable, Sendable {
    var id = UUID()
    var name = ""
    var host = ""
    var user = ""
    var port: Int?
    var executable = "ruwac"
    // Version 0.1 bookmarks contain only the fields above.
    var details: MachineDetails?
    var groupCredentials: GroupCredentialRouting? = nil

    private enum CodingKeys: String, CodingKey {
        case id, name, host, user, port, executable, details
    }

    static let example = Machine(id: UUID(uuidString: "AFA0A717-58D6-43E2-9D1F-FAFC0B35A932")!, name: "Sample workspace")
    static let local = Machine(id: UUID(uuidString: "AFA0A717-58D6-43E2-9D1F-FAFC0B35A931")!, name: "Local Sessions")
    var isExample: Bool { id == Self.example.id }
    var isLocal: Bool { id == Self.local.id }
    var profile: MachineDetails { details ?? MachineDetails() }

    func copyForEditing() -> Machine {
        var copy = self
        copy.id = UUID()
        copy.name = String(name.prefix(251)) + " Copy"
        var settings = profile
        settings.lastUsed = nil
        settings.ssh.savedPassword = nil
        settings.inheritance?.sshCredential = false
        settings.inheritance?.rdpCredential = false
        if settings.rdp.trust?.hasPrefix("pin-") == true { settings.rdp.trust = nil }
        copy.details = settings
        copy.groupCredentials = nil
        return copy
    }

    func matches(_ query: String) -> Bool {
        let fields = [name, profile.group, host, user, profile.rdp.host, profile.rdp.username,
                      profile.connection.rawValue] + profile.tags
        return query.split(whereSeparator: \.isWhitespace).allSatisfy { term in
            fields.contains { $0.localizedStandardContains(String(term)) }
        }
    }

    func validate() throws {
        guard !name.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty, Self.singleLine(name, limit: 256),
              Self.singleLine(profile.group, limit: 1_024),
              Self.singleLine(profile.network ?? "", limit: 1_024), Self.singleLine(profile.gateway ?? "", limit: 1_024),
              profile.tags.count <= 32,
              profile.tags.allSatisfy({ Self.singleLine($0, limit: 128) }) else {
            throw DesktopError.failed("Enter a machine name and keep group names and tags on a single line.")
        }
        if profile.connection.usesSSH { try validateSSH() }
        if profile.connection.usesRDP { try profile.rdp.validate() }
        try profile.agents.validate()
    }

    func sshArguments(interactive: Bool = false, allowPrompt: Bool = false) throws -> [String] {
        try validateSSH()
        var args = [interactive ? "-tt" : "-T", "-o", "StrictHostKeyChecking=yes",
                    "-o", "UpdateHostKeys=no", "-o", "BatchMode=\((allowPrompt || profile.ssh.savedPassword == true) ? "no" : "yes")",
                    "-o", "ForwardAgent=no", "-o", "ForwardX11=no", "-o", "ClearAllForwardings=yes",
                    "-o", "ConnectTimeout=7"]
        if profile.ssh.savedPassword == true {
            args += ["-o", "PreferredAuthentications=password", "-o", "PubkeyAuthentication=no",
                     "-o", "KbdInteractiveAuthentication=no", "-o", "NumberOfPasswordPrompts=1"]
        }
        args += profile.ssh.arguments()
        if let port { args += ["-p", String(port)] }
        if !user.isEmpty { args += ["-l", user] }
        return args + ["--", host]
    }

    private func validateSSH() throws {
        guard profile.connection.usesSSH, Self.validHost(host),
              user.isEmpty || Self.syntax(user, #"\A[A-Za-z0-9_][A-Za-z0-9_.-]{0,63}\z"#),
              port.map((1...65_535).contains) ?? true,
              executable == "ruwac" || (executable.hasPrefix("/") && Self.singleLine(executable, limit: 1_024)) else {
            throw DesktopError.invalidMachine
        }
        if let issue = groupCredentials?.sshIssue { throw DesktopError.failed(issue) }
        try profile.ssh.validate()
    }

    static func validHost(_ value: String) -> Bool {
        if value.contains(":") {
            var address = in6_addr()
            return value.withCString { inet_pton(AF_INET6, $0, &address) == 1 }
        }
        return syntax(value, #"\A[A-Za-z0-9_][A-Za-z0-9_.-]{0,252}\z"#)
    }

    static func syntax(_ value: String, _ pattern: String) -> Bool {
        value.range(of: pattern, options: .regularExpression) != nil
    }

    static func singleLine(_ value: String, limit: Int) -> Bool {
        value.utf8.count <= limit && !value.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains)
    }
}
