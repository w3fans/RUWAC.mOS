import CoreGraphics
import Foundation
import Observation
import Security

struct RDPCertificateReview: Decodable, Equatable, Sendable {
    let host: String
    let port: Int
    let fingerprint: String
    let token: String
    let subject: String
    let issuer: String
    let validFrom: String
    let validUntil: String
    let validNow: Bool
    let changed: Bool
    let previous: String?
}

private struct RDPWorkerStatus: Decodable, Sendable {
    let phase: String?
    let message: String?
    let certificate: RDPCertificateReview?
    let clipboardStatus: String?
    let handovers: Int?
    let transportGeneration: Int?
    let remoteGraphicsAvailable: Bool?
}

private struct RDPWorkerConfiguration: Encodable {
    let host: String
    let port: Int
    let username: String
    let domain: String
    let password: String
    let trust: String?
    let reconnect: Bool
    let clipboard: Bool
    let clipboardPolicy: String
    let width: Int
    let height: Int
}

enum RDPKeychain {
    private static let service = "com.pzb.ruwac.mac.remote-desktop"

    private static func query(for id: UUID, settings: RDPPreferences, gnome: Bool) -> [String: Any] {
        [kSecClass as String: kSecClassGenericPassword,
         kSecAttrService as String: gnome ? service + ".gnome" : service,
         kSecAttrAccount as String: "\(id.uuidString)|\(settings.host.lowercased())|\(settings.port ?? 3389)|\(settings.domain)|\(gnome ? settings.gnomeUsername ?? "" : settings.username)"]
    }

    static func usesGroupServicePassword(for machine: Machine, settings: RDPPreferences) -> Bool {
        guard machine.groupCredentials?.rdpSource != nil else { return false }
        let endpoint = machine.profile.rdp
        return endpoint.host == settings.host && endpoint.port == settings.port
            && endpoint.username == settings.username && endpoint.domain == settings.domain
    }

    static func servicePassword(for machine: Machine, settings: RDPPreferences) throws -> String? {
        if let issue = machine.groupCredentials?.rdpIssue { throw DesktopError.failed(issue) }
        if let source = machine.groupCredentials?.rdpSource, usesGroupServicePassword(for: machine, settings: settings) {
            return try password(for: source.id, settings: source.settings)
        }
        return try password(for: machine.id, settings: settings)
    }

    static func password(for id: UUID, settings: RDPPreferences, gnome: Bool = false) throws -> String? {
        var search = query(for: id, settings: settings, gnome: gnome)
        search[kSecMatchLimit as String] = kSecMatchLimitOne
        search[kSecReturnData as String] = true
        var item: CFTypeRef?
        let result = SecItemCopyMatching(search as CFDictionary, &item)
        if result == errSecItemNotFound { return nil }
        guard result == errSecSuccess, let bytes = item as? Data, let value = String(data: bytes, encoding: .utf8) else {
            throw DesktopError.failed("RUWAC could not read the Remote Desktop password from Keychain.")
        }
        return value
    }

    static func save(_ password: String, for id: UUID, settings: RDPPreferences, gnome: Bool = false) throws {
        let search = query(for: id, settings: settings, gnome: gnome)
        let secret = Data(password.utf8)
        let result = SecItemUpdate(search as CFDictionary, [kSecValueData: secret] as CFDictionary)
        if result == errSecItemNotFound {
            var attributes = search
            attributes[kSecValueData as String] = secret
            guard SecItemAdd(attributes as CFDictionary, nil) == errSecSuccess else {
                throw DesktopError.failed("RUWAC could not save this password in Keychain.")
            }
        } else if result != errSecSuccess {
            throw DesktopError.failed("RUWAC could not update this password in Keychain.")
        }
    }

    static func insertServicePasswordIfMissing(_ password: String, for machine: Machine) throws -> Bool {
        let settings = machine.profile.rdp
        guard !usesGroupServicePassword(for: machine, settings: settings),
              !password.isEmpty, Machine.singleLine(password, limit: 4_096) else {
            throw DesktopError.failed("RUWAC could not import a Remote Desktop service password.")
        }
        var attributes = query(for: machine.id, settings: settings, gnome: false)
        attributes[kSecValueData as String] = Data(password.utf8)
        let status = SecItemAdd(attributes as CFDictionary, nil)
        if status == errSecDuplicateItem { return false }
        guard status == errSecSuccess else { throw DesktopError.failed("RUWAC could not import the Remote Desktop password into Keychain.") }
        return true
    }

    static func forget(id: UUID, settings: RDPPreferences, gnome: Bool = false) throws {
        let status = SecItemDelete(query(for: id, settings: settings, gnome: gnome) as CFDictionary)
        guard status == errSecSuccess || status == errSecItemNotFound else {
            throw DesktopError.failed("RUWAC could not remove this password from Keychain.")
        }
    }
}

@MainActor
@Observable
final class RDPWorker {
    private final class GNOMEConnection {
        weak var owner: RDPWorker?
        var retiring: (process: Process, notBefore: ContinuousClock.Instant)?

        var ready: Bool {
            guard let retiring else { return true }
            return !retiring.process.isRunning && .now >= retiring.notBefore
        }
    }

    private static var gnomeConnections: [RDPPreferences.GNOMEEndpoint: GNOMEConnection] = [:]

    let selectionRelay = PrimaryRelay()
    private(set) var frame: CGImage?
    private var remoteGraphicsAvailable = false
    var hasRemoteFrame: Bool { remoteGraphicsAvailable && frame != nil }
    private(set) var phase = "ready"
    private(set) var message = ""
    private(set) var certificate: RDPCertificateReview?
    private(set) var clipboardIssue: String?
    private(set) var incomingClipboard: RDPClipboard?
    private(set) var handovers = 0
    private(set) var transportGeneration = 0
    private(set) var decodedUpdates = 0
    @ObservationIgnored private(set) var attemptedConnection = false
    @ObservationIgnored private var process: Process?
    @ObservationIgnored private var input: BoundedPipeWriter?
    @ObservationIgnored private var output: Task<Void, Never>?
    @ObservationIgnored private var generation = UUID()
    @ObservationIgnored private var gnomeEndpoint: RDPPreferences.GNOMEEndpoint?
    @ObservationIgnored private var pendingStart: Task<Void, Never>?

    var isRunning: Bool { ["connecting", "reconnecting", "connected"].contains(phase) }

    func start(settings: RDPPreferences, password: String, width: Int = 1280, height: Int = 720) throws {
        attemptedConnection = true
        try settings.validate()
        guard !settings.username.isEmpty, !password.isEmpty, password.utf8.count <= 4096 else {
            throw DesktopError.failed("Enter the Remote Desktop service username and password.")
        }
        let helper = Bundle.main.bundleURL.appending(path: "Contents/Helpers/ruwac-macos-rdp")
        guard FileManager.default.isExecutableFile(atPath: helper.path) else {
            throw DesktopError.failed("The native Remote Desktop helper is missing from this build.")
        }
        let config = RDPWorkerConfiguration(host: settings.host, port: settings.port ?? 3389,
                                            username: settings.username, domain: settings.domain, password: password,
                                            trust: settings.trust, reconnect: settings.reconnect,
                                            clipboard: settings.sharing != .off, clipboardPolicy: settings.sharing.rawValue,
                                            width: width, height: height)
        let configuration = try JSONEncoder().encode(config)
        close()
        if let endpoint = settings.gnomeEndpoint {
            Self.gnomeConnections = Self.gnomeConnections.filter { $0.value.owner != nil || !$0.value.ready }
            let connection = Self.gnomeConnections[endpoint] ?? GNOMEConnection()
            connection.owner?.close(message: "A new connection to this GNOME endpoint replaced this one.")
            connection.owner = self
            Self.gnomeConnections[endpoint] = connection
            gnomeEndpoint = endpoint
            if !connection.ready {
                phase = "connecting"
                message = "Waiting for the previous GNOME connection to close…"
                pendingStart = Task { [weak self] in
                    let deadline = ContinuousClock.now + .seconds(8)
                    while !connection.ready && ContinuousClock.now < deadline {
                        do { try await Task.sleep(for: .milliseconds(50)) }
                        catch { return }
                    }
                    guard !Task.isCancelled, let self, connection.owner === self else { return }
                    self.pendingStart = nil
                    do {
                        guard connection.ready else {
                            throw DesktopError.failed("The previous GNOME connection is still closing. Reconnect to try again.")
                        }
                        connection.retiring = nil
                        try self.launch(helper: helper, configuration: configuration)
                    } catch {
                        self.close(message: error.localizedDescription)
                        self.phase = "error"
                    }
                }
                return
            }
            connection.retiring = nil
        }
        do { try launch(helper: helper, configuration: configuration) }
        catch { close(); throw error }
    }

    private func launch(helper: URL, configuration: Data) throws {
        let child = Process()
        let outgoing = Pipe()
        let incoming = Pipe()
        child.executableURL = helper
        child.standardInput = outgoing
        child.standardOutput = incoming
        child.standardError = FileHandle.nullDevice
        try child.run()
        process = child
        let writer = BoundedPipeWriter(handle: outgoing.fileHandleForWriting)
        input = writer
        phase = "connecting"
        message = "Connecting…"
        let current = generation
        let reader = incoming.fileHandleForReading
        output = Task.detached(priority: .userInitiated) { [weak self] in
            while !Task.isCancelled, let packet = try? RDPWire.read(reader) {
                guard packet.payload.count > 0 else { continue }
                if packet.kind == 16, let image = RDPWire.image(packet.payload) {
                    await self?.accept(image, generation: current)
                } else if packet.kind == 0, let status = try? JSONDecoder().decode(RDPWorkerStatus.self, from: packet.payload) {
                    await self?.accept(status, generation: current)
                } else if packet.kind == 1 || packet.kind == 2 {
                    await self?.accept(RDPClipboard(kind: packet.kind, payload: packet.payload), generation: current)
                }
            }
            try? reader.close()
            await self?.finished(generation: current)
        }
        guard writer.send(kind: 0, payload: configuration) else {
            throw DesktopError.failed("Could not start the Remote Desktop helper.")
        }
    }

    func send(_ object: [String: Any], droppable: Bool = false) {
        guard let input, let data = try? JSONSerialization.data(withJSONObject: object) else { return }
        if !input.send(kind: 0, payload: data, droppable: droppable) && !droppable {
            close()
            phase = "error"
            message = "Remote Desktop input is stalled. Reconnect to continue."
        }
    }

    func clipboard(kind: UInt8, payload: Data) {
        guard payload.count <= 16 * 1024 * 1024 else { return }
        _ = input?.send(kind: kind, payload: payload, droppable: true)
    }

    func close(message: String = "") {
        selectionRelay.stop()
        generation = UUID()
        pendingStart?.cancel()
        pendingStart = nil
        if let process, process.isRunning { process.terminate() }
        releaseGNOMEEndpoint()
        output?.cancel()
        input?.close()
        process = nil
        input = nil
        output = nil
        frame = nil
        remoteGraphicsAvailable = false
        certificate = nil
        clipboardIssue = nil
        incomingClipboard = nil
        handovers = 0
        transportGeneration = 0
        decodedUpdates = 0
        phase = "ready"
        self.message = message
    }

    private func releaseGNOMEEndpoint() {
        guard let endpoint = gnomeEndpoint else { return }
        gnomeEndpoint = nil
        guard let connection = Self.gnomeConnections[endpoint], connection.owner === self else { return }
        connection.owner = nil
        if let process {
            // GNOME needs time to release the session after the helper closes the socket.
            connection.retiring = (process, .now + .milliseconds(1_500))
        }
        if connection.ready { Self.gnomeConnections.removeValue(forKey: endpoint) }
    }

    private func accept(_ image: CGImage, generation: UUID) {
        guard self.generation == generation else { return }
        frame = image
        decodedUpdates += 1
    }

    private func accept(_ status: RDPWorkerStatus, generation: UUID) {
        guard self.generation == generation else { return }
        if let phase = status.phase { self.phase = phase }
        if let message = status.message { self.message = message }
        if let certificate = status.certificate { self.certificate = certificate }
        if let clipboardStatus = status.clipboardStatus { self.clipboardIssue = clipboardStatus }
        if let handovers = status.handovers { self.handovers = handovers }
        if let transportGeneration = status.transportGeneration {
            if transportGeneration != self.transportGeneration {
                frame = nil
                remoteGraphicsAvailable = false
            }
            self.transportGeneration = transportGeneration
            if let remoteGraphicsAvailable = status.remoteGraphicsAvailable {
                self.remoteGraphicsAvailable = remoteGraphicsAvailable
            }
        }
    }

    private func accept(_ clipboard: RDPClipboard, generation: UUID) {
        if self.generation == generation { incomingClipboard = clipboard }
    }

    private func finished(generation: UUID) {
        guard self.generation == generation else { return }
        releaseGNOMEEndpoint()
        input?.close()
        process = nil
        input = nil
        output = nil
        if isRunning {
            phase = "disconnected"
            message = "Remote Desktop disconnected."
        }
    }
}

struct RDPClipboard: Equatable, Sendable {
    let id = UUID()
    let kind: UInt8
    let payload: Data
}

enum RDPWire {
    static func read(_ handle: FileHandle) throws -> (kind: UInt8, payload: Data)? {
        guard let encodedLength = try exact(4, from: handle) else { return nil }
        let length = encodedLength.reduce(0) { $0 << 8 | Int($1) }
        guard (1...(64 * 1024 * 1024 + 5)).contains(length),
              let header = try exact(1, from: handle)?.first,
              let contents = try exact(length - 1, from: handle) else { throw DesktopError.invalidReply }
        return (header, contents)
    }

    private static func exact(_ count: Int, from handle: FileHandle) throws -> Data? {
        var output = Data()
        while output.count < count {
            guard let chunk = try handle.read(upToCount: min(count - output.count, 1_048_576)), !chunk.isEmpty else {
                return nil
            }
            output.append(chunk)
        }
        return output
    }

    static func image(_ frame: Data) -> CGImage? {
        guard frame.count >= 4 else { return nil }
        let sizes = Array(frame.prefix(4))
        let width = Int(sizes[0]) << 8 | Int(sizes[1])
        let height = Int(sizes[2]) << 8 | Int(sizes[3])
        guard (1...4096).contains(width), (1...4096).contains(height), frame.count == 4 + width * height * 4,
              let provider = CGDataProvider(data: Data(frame.dropFirst(4)) as CFData) else { return nil }
        return CGImage(width: width, height: height, bitsPerComponent: 8, bitsPerPixel: 32,
                       bytesPerRow: width * 4, space: CGColorSpace(name: CGColorSpace.sRGB) ?? CGColorSpaceCreateDeviceRGB(),
                       bitmapInfo: [.byteOrder32Little, CGBitmapInfo(rawValue: CGImageAlphaInfo.noneSkipFirst.rawValue)],
                       provider: provider, decode: nil, shouldInterpolate: true, intent: .defaultIntent)
    }
}

final class BoundedPipeWriter: @unchecked Sendable {
    private struct Pending {
        var count = 0
        var bytes = 0
        var closed = false
    }

    private let handle: FileHandle
    private let queue = DispatchQueue(label: "ruwac.pipe.input")
    private let lock = NSLock()
    private var pending = Pending()

    init(handle: FileHandle) { self.handle = handle }

    func send(kind: UInt8, payload: Data, droppable: Bool = false) -> Bool {
        let length = UInt32(payload.count + 1)
        let header = Data([UInt8(truncatingIfNeeded: length >> 24), UInt8(truncatingIfNeeded: length >> 16),
                           UInt8(truncatingIfNeeded: length >> 8), UInt8(truncatingIfNeeded: length), kind])
        return send(payload, header: header, droppable: droppable)
    }

    func send(_ payload: Data, header: Data = Data(), droppable: Bool = false) -> Bool {
        let allowed = lock.withLock {
            let countLimit = droppable ? 32 : 256
            guard !pending.closed, pending.count < countLimit, pending.bytes + payload.count <= 20 * 1024 * 1024 else {
                return false
            }
            pending.count += 1
            pending.bytes += payload.count
            return true
        }
        guard allowed else { return false }
        queue.async { [self] in
            defer { lock.withLock { pending.count -= 1; pending.bytes -= payload.count } }
            guard !lock.withLock({ pending.closed }) else { return }
            do {
                if !header.isEmpty { try handle.write(contentsOf: header) }
                try handle.write(contentsOf: payload)
            } catch { close() }
        }
        return true
    }

    func close() {
        let shouldClose = lock.withLock {
            guard !pending.closed else { return false }
            pending.closed = true
            return true
        }
        if shouldClose { queue.async { [handle] in try? handle.close() } }
    }
}
