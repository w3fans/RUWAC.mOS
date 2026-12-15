import AppKit
import SwiftUI
import UniformTypeIdentifiers

struct RemoteDesktopWorkspace: View {
    private struct PendingConnection {
        let id = UUID()
        let settings: RDPPreferences
        let useSavedCredentials: Bool
        let savedProfile: Machine?
    }

    @Environment(\.workspaceSelection) private var workspaceSelection
    @AppStorage(MachineLibraryStore.libraryKey) private var profiles = Data()
    @AppStorage(MachineLibraryStore.groupsKey) private var groups = Data()
    let machine: Machine
    let active: Bool
    let autoConnect: Bool
    let saveTrust: (String?) -> Void

    let worker: RDPWorker
    private let readServicePassword: (Machine, RDPPreferences) throws -> String?
    @State private var settings: RDPPreferences
    @State private var password = ""
    @State private var remember = false
    @State private var focused = false
    @State private var initialized = false
    @State private var issue: String?
    @State private var clipboardCount = -1
    @State private var incomingCount: Int?
    @State private var explicitReceiveUntil: Date?
    @State private var pendingReview: RDPCertificateReview?
    @State private var chooseCA = false
    @State private var gnomePassword = ""
    @State private var assistance: GNOMESignIn?
    @State private var assistanceStatus: String?
    @State private var relayGeneration: Int?
    @State private var focusRequest = 0
    @State private var approveWhenFocused = false
    @State private var currentProfile: Machine?
    @State private var viewport = RDPViewportStability()
    @State private var pendingConnection: PendingConnection?

    init(machine: Machine, active: Bool, autoConnect: Bool = true, worker: RDPWorker,
         readServicePassword: @escaping (Machine, RDPPreferences) throws -> String? = RDPKeychain.servicePassword(for:settings:),
         saveTrust: @escaping (String?) -> Void) {
        self.machine = machine
        self.active = active
        self.autoConnect = autoConnect
        self.worker = worker
        self.readServicePassword = readServicePassword
        self.saveTrust = saveTrust
        _settings = State(initialValue: machine.profile.rdp)
    }

    var body: some View {
        let connectionRequest = pendingConnection
        VStack(spacing: 0) {
            controls
            Divider()
            GeometryReader { geometry in
                viewportContent(height: geometry.size.height)
                    .frame(width: geometry.size.width, height: geometry.size.height)
                    .clipped()
                    .onChange(of: RDPViewportSize(geometry.size), initial: true) { _, size in
                        viewport.record(size, at: .now)
                    }
            }
        }
        .onAppear {
            refreshSelectionProfile()
            guard !initialized else { return }
            initialized = true
            if autoConnect, !worker.attemptedConnection {
                connect(usingSavedCredentials: true)
            } else {
                _ = loadInitialCredentials()
            }
        }
        // Use the request that supplied the task ID. A cancelled nil-ID task
        // can still run after onAppear has installed the first request.
        .task(id: connectionRequest?.id) {
            guard let connectionRequest else { return }
            await connectWhenSized(connectionRequest)
        }
        .onChange(of: settings) { _, current in
            if let pendingConnection, pendingConnection.settings != current {
                self.pendingConnection = nil
            }
        }
        .onChange(of: worker.certificate) { _, review in pendingReview = review }
        .onChange(of: worker.incomingClipboard) { _, item in
            if let item { receiveClipboard(item) }
        }
        .onChange(of: active) { _, selected in
            if !selected {
                explicitReceiveUntil = nil
                worker.send(["kind": "clipboard_suspend"])
            }
            updateSelectionRelay()
        }
        .onChange(of: workspaceSelection?.revision) { _, _ in updateSelectionRelay() }
        .onChange(of: profiles) { _, _ in
            cancelIfSavedProfileChanged()
            refreshSelectionProfile()
            updateSelectionRelay()
        }
        .onChange(of: groups) { _, _ in
            cancelIfSavedProfileChanged()
            refreshSelectionProfile()
            updateSelectionRelay()
        }
        .onChange(of: settings.username) { _, _ in
            if machine.groupCredentials?.rdpSource != nil {
                password = ""
                remember = false
            }
        }
        .onChange(of: worker.phase) { _, _ in updateSelectionRelay() }
        .onDisappear {
            pendingConnection = nil
            viewport.record(nil, at: .now)
            worker.selectionRelay.stop()
        }
        .onReceive(Timer.publish(every: 0.15, on: .main, in: .common).autoconnect()) { _ in
            if assistance == nil { sendClipboard() }
            advanceAssistance()
            updateSelectionRelay()
        }
        .sheet(item: $pendingReview, content: reviewCertificate)
        .fileImporter(isPresented: $chooseCA, allowedContentTypes: [.data]) { result in
            do {
                let file = try result.get()
                let info = try file.resourceValues(forKeys: [.isRegularFileKey, .fileSizeKey])
                guard info.isRegularFile == true, let size = info.fileSize, (1...1_048_576).contains(size) else {
                    throw DesktopError.failed("Choose a PEM CA certificate file under 1 MiB.")
                }
                settings.trust = file.path
                settings.useSystemTrust = nil
                saveTrust(file.path)
            } catch { issue = error.localizedDescription }
        }
    }

    private var displayMode: RDPPreferences.Display { worker.displayOverride ?? settings.display }

    private var controls: some View {
        HStack {
            Label(machine.name, systemImage: "display").font(.headline).lineLimit(1)
            let connectionStatus = worker.isRunning ? assistanceStatus ?? worker.message : worker.message
            let status = pendingConnection == nil ? connectionStatus : "Waiting for workspace size…"
            if !status.isEmpty {
                Text(status).foregroundStyle(.secondary).lineLimit(1).help(status)
            }
            Spacer()
            if let clipboardIssue = worker.clipboardIssue {
                Image(systemName: "exclamationmark.circle").help(clipboardIssue).accessibilityLabel(clipboardIssue)
            }
            if let selectionIssue = worker.selectionRelay.message {
                Image(systemName: "cursorarrow.rays").help(selectionIssue).accessibilityLabel(selectionIssue)
            }
            Picker("Display", selection: Binding(get: { displayMode }, set: { worker.displayOverride = $0 })) {
                ForEach(RDPPreferences.Display.allCases) { Text($0.title).tag($0) }
            }
            .labelsHidden()
            .fixedSize()
            if worker.isRunning {
                Button("Disconnect") { worker.close() }
                Menu("Display Actions") {
                    Button("Toggle Full Screen") { NSApp.keyWindow?.toggleFullScreen(nil) }
                    Button("Send Ctrl-Alt-Delete") { sendWindowsSecurityKeys() }
                    if settings.selectionRoute != nil, worker.selectionRelay.state == .failed
                        || selectionSendEnabled && worker.selectionRelay.state != .ready {
                        Button(worker.selectionRelay.state == .failed ? "Retry Selection Connection" : "Authorize Selection Connection") {
                            if worker.selectionRelay.state == .failed { worker.selectionRelay.stop() }
                            approveWhenFocused = true
                            focusRequest &+= 1
                            updateSelectionRelay()
                        }.disabled(worker.selectionRelay.state == .approving)
                    }
                    if settings.sharing == .manual {
                        Button("Send Clipboard") { sendClipboard(explicitly: true) }
                        Button("Receive Clipboard") {
                            guard active, worker.phase == "connected", assistance == nil else { return }
                            explicitReceiveUntil = Date.now.addingTimeInterval(5)
                            worker.send(["kind": "clipboard_receive"])
                        }
                    }
                }.fixedSize()
            } else if pendingConnection != nil {
                Button("Cancel Connection") { pendingConnection = nil }
            }
        }
        .padding(10)
        .background(.bar)
    }

    private func viewportContent(height: CGFloat) -> some View {
        ZStack {
            if worker.isRunning {
                RDPCanvas(image: worker.frame, display: displayMode, selected: active,
                          send: sendManual, focus: setFocus, resize: requestResize,
                          selectionPaste: selectionPaste, focusRequest: focusRequest)
                if worker.frame == nil {
                    ProgressView(worker.message.isEmpty ? "Connecting…" : worker.message)
                        .padding(18).background(.regularMaterial, in: RoundedRectangle(cornerRadius: 8))
                }
                if assistance != nil, worker.frame != nil {
                    VStack(spacing: 12) {
                        ProgressView("Signing in to GNOME…")
                        Button("Cancel Sign-In") { stopAssistance() }
                    }
                    .padding(22).background(.regularMaterial, in: RoundedRectangle(cornerRadius: 10))
                }
            } else {
                ScrollView { connectionForm.frame(minHeight: height) }
                    .disabled(pendingConnection != nil)
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }

    private var connectionForm: some View {
        VStack(alignment: .leading, spacing: 14) {
            Label("Remote Desktop", systemImage: "display").font(.title2.bold())
            Text("\(settings.host):\(settings.port ?? 3389)").foregroundStyle(.secondary)
            Text(settings.serverMode.title).font(.subheadline).foregroundStyle(.secondary)
            TextField("Service username", text: $settings.username).textFieldStyle(.roundedBorder)
            SecureField("Service password", text: $password).textFieldStyle(.roundedBorder)
            if usesSharedServicePassword {
                Text("This connection uses the group’s saved service credential.").font(.caption).foregroundStyle(.secondary)
            }
            if !usesSharedServicePassword || settings.assistsGNOMELogin {
                Toggle(usesSharedServicePassword ? "Save GNOME password in Keychain" : "Save password in Keychain", isOn: $remember)
            }
            if settings.assistsGNOMELogin {
                Divider()
                Text("GNOME Remote Login").font(.headline)
                if let username = settings.gnomeUsername, !username.isEmpty {
                    LabeledContent("Linux username", value: username)
                    SecureField("Linux password", text: $gnomePassword).textFieldStyle(.roundedBorder)
                } else {
                    Text("Set the Linux username in the machine’s GNOME settings.").foregroundStyle(.secondary)
                }
            }
            if let issue { Text(issue).foregroundStyle(.red).textSelection(.enabled) }
            if worker.phase == "error" { Text(worker.message).foregroundStyle(.red).textSelection(.enabled) }
            HStack {
                Menu("Connection Options") {
                    Button("Choose a CA Certificate…") { chooseCA = true }
                    if settings.trust != nil {
                        Button("Restore System Certificate Trust") {
                            settings.trust = nil
                            settings.useSystemTrust = true
                            saveTrust(nil)
                        }
                    }
                    Button(usesSharedServicePassword ? "Forget Saved GNOME Password" : "Forget Saved Password") {
                        do {
                            if !usesSharedServicePassword {
                                try RDPKeychain.forget(id: machine.id, settings: settings)
                                password = ""
                            }
                            try RDPKeychain.forget(id: machine.id, settings: settings, gnome: true)
                            gnomePassword = ""
                            remember = false
                        } catch { issue = error.localizedDescription }
                    }
                    .disabled(usesSharedServicePassword && !settings.assistsGNOMELogin)
                    Button("Open in Installed Remote Desktop Client") {
                        do { try ExternalRemoteDesktop.open(settings) }
                        catch { issue = error.localizedDescription }
                    }
                }
                Spacer()
                Button("Connect") { connect() }.keyboardShortcut(.defaultAction)
                    .disabled(password.isEmpty || settings.username.isEmpty)
            }
        }
        .padding(24)
        .frame(maxWidth: 460)
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }

    private var usesSharedServicePassword: Bool {
        RDPKeychain.usesGroupServicePassword(for: machine, settings: settings)
    }

    private func loadInitialCredentials() -> Bool {
        do {
            if settings.assistsGNOMELogin {
                gnomePassword = try RDPKeychain.password(for: machine.id, settings: settings, gnome: true) ?? ""
            }
            if let saved = try readServicePassword(machine, settings) {
                password = saved
                remember = !usesSharedServicePassword
                return true
            }
        } catch { issue = error.localizedDescription }
        return false
    }

    private func connect(usingSavedCredentials: Bool = false) {
        issue = nil
        if displayMode == .dynamic {
            pendingConnection = PendingConnection(settings: settings, useSavedCredentials: usingSavedCredentials,
                                                  savedProfile: savedProfile)
        } else if !usingSavedCredentials || loadInitialCredentials() {
            startConnection()
        }
    }

    private var savedProfile: Machine? {
        MachineLibraryStore().effectiveMachines().first { $0.id == machine.id }
    }

    private func cancelIfSavedProfileChanged() {
        guard let original = pendingConnection?.savedProfile else { return }
        let current = savedProfile
        if current?.profile.rdp != original.profile.rdp
            || current?.groupCredentials?.rdpSource != original.groupCredentials?.rdpSource
            || current?.groupCredentials?.rdpIssue != original.groupCredentials?.rdpIssue {
            pendingConnection = nil
        }
    }

    @MainActor private func connectWhenSized(_ request: PendingConnection) async {
        let deadline = ContinuousClock.now + .seconds(15)
        while !Task.isCancelled, pendingConnection?.id == request.id, settings == request.settings, !worker.isRunning {
            let now = ContinuousClock.now
            if now >= deadline {
                pendingConnection = nil
                issue = "The workspace size is unavailable. Reconnect to try again."
                return
            }
            if let size = viewport.settled(at: now) {
                pendingConnection = nil
                if !request.useSavedCredentials || loadInitialCredentials() {
                    startConnection(viewport: size)
                }
                return
            }
            do { try await Task.sleep(for: .milliseconds(25)) }
            catch { return }
        }
        if !Task.isCancelled, pendingConnection?.id == request.id { pendingConnection = nil }
    }

    private func startConnection(viewport: RDPViewportSize? = nil) {
        issue = nil
        assistance = nil
        assistanceStatus = nil
        focused = false
        clipboardCount = -1
        incomingCount = nil
        explicitReceiveUntil = nil
        do {
            if let issue = machine.groupCredentials?.rdpIssue { throw DesktopError.failed(issue) }
            if remember {
                if !usesSharedServicePassword {
                    try RDPKeychain.save(password, for: machine.id, settings: settings)
                }
                if settings.assistsGNOMELogin, !gnomePassword.isEmpty {
                    try RDPKeychain.save(gnomePassword, for: machine.id, settings: settings, gnome: true)
                }
            }
            if let viewport {
                try worker.start(settings: settings, password: password, width: viewport.width, height: viewport.height)
            } else {
                try worker.start(settings: settings, password: password)
            }
            if settings.assistsGNOMELogin, settings.gnomeUsername?.isEmpty == false, !gnomePassword.isEmpty {
                assistance = GNOMESignIn(initialHandover: worker.handovers)
            }
            if settings.fullscreen, (viewport == nil || active), NSApp.keyWindow?.styleMask.contains(.fullScreen) == false {
                NSApp.keyWindow?.toggleFullScreen(nil)
            }
        } catch { issue = error.localizedDescription }
    }

    private func reviewCertificate(_ certificate: RDPCertificateReview) -> some View {
        VStack(alignment: .leading, spacing: 12) {
            Text(certificate.changed ? "Remote Desktop Certificate Changed" : "Review Remote Desktop Certificate")
                .font(.title2.bold())
            LabeledContent("Endpoint", value: "\(certificate.host):\(certificate.port)")
            LabeledContent("Subject", value: certificate.subject)
            LabeledContent("Issuer", value: certificate.issuer)
            LabeledContent("Valid until", value: certificate.validUntil)
            Text("SHA-256 fingerprint")
            Text(verbatim: certificate.fingerprint).font(.system(.callout, design: .monospaced)).textSelection(.enabled)
            Text("Compare the fingerprint with the value provided by the server administrator. Approval applies only to this endpoint.")
                .foregroundStyle(.secondary)
            if !certificate.validNow { Text("This certificate is expired or is not yet valid.").foregroundStyle(.red) }
            HStack {
                Spacer()
                Button("Cancel") { pendingReview = nil }.keyboardShortcut(.cancelAction)
                Button("Trust Verified Certificate & Reconnect") {
                    settings.trust = certificate.token
                    settings.useSystemTrust = nil
                    saveTrust(certificate.token)
                    pendingReview = nil
                    connect()
                }
                .disabled(!certificate.validNow)
            }
        }
        .padding(22)
        .frame(width: 495)
    }

    private func setFocus(_ value: Bool) {
        focused = value && active
        worker.send(["kind": "focus", "active": focused])
        if focused {
            clipboardCount = -1
            if assistance == nil { sendClipboard() }
        } else if let attempt = assistance, attempt.generation != nil, attempt.stage != .submitted || !active {
            stopAssistance()
        }
        updateSelectionRelay()
    }

    private var selectionRouteCurrent: Bool {
        guard settings.selectionRoute != nil, let saved = currentProfile else { return false }
        let now = saved.profile.rdp
        return now.selectionRoute == settings.selectionRoute && now.host == settings.host && now.port == settings.port
            && now.username == settings.username && now.domain == settings.domain && now.trust == settings.trust
            && now.sharing == settings.sharing && saved.profile.ssh == machine.profile.ssh
    }

    private func refreshSelectionProfile() {
        guard settings.selectionRoute != nil else { return }
        currentProfile = MachineLibraryStore().effectiveMachines().first { $0.id == machine.id }
    }

    private var relayActive: Bool {
        active && focused && NSApp.isActive && worker.phase == "connected" && assistance == nil && selectionRouteCurrent
    }

    private var selectionSendEnabled: Bool {
        settings.selectionRoute?.paste == true && settings.sharing != .receive && settings.sharing != .off
    }

    private func updateSelectionRelay() {
        let relay = worker.selectionRelay
        guard settings.selectionRoute != nil else { return }
        guard worker.phase == "connected", selectionRouteCurrent, settings.sharing != .off else {
            if relay.state != .idle { relay.stop() }
            approveWhenFocused = false
            return
        }
        if worker.transportGeneration != relayGeneration {
            relay.stop()
            relayGeneration = worker.transportGeneration
        }
        let allowed = relayActive
        if allowed && relay.state == .idle, let canvas = NSApp.keyWindow?.firstResponder as? RDPImageView {
            do {
                let launch = try PrimaryRelayCommand.launch(for: machine, settings: settings)
                let origin = relay.origin
                relay.start(launch) { [weak canvas, weak worker, weak selection = workspaceSelection] text, initial in
                    guard canvas?.hasSelectionFocus == true, worker?.phase == "connected" else { return }
                    selection?.rememberRemote(text, from: origin, initial: initial)
                }
            } catch {
                relay.configurationFailed()
            }
        }
        let send = allowed && selectionSendEnabled
        let receive = allowed && settings.sharing.receivesAutomatically
        relay.tick(.init(send: send, receive: receive,
                         revision: workspaceSelection?.outboundRevision(excluding: relay.origin) ?? 0))
        if approveWhenFocused && send && relay.state == .approvalNeeded {
            approveWhenFocused = false
            relay.authorize()
        } else if relay.state == .failed || relay.state == .ready { approveWhenFocused = false }
    }

    private func selectionPaste(window: NSWindow, current: @escaping () -> Bool, finish: @escaping (Bool) -> Void) -> Bool {
        let relay = worker.selectionRelay
        guard settings.selectionRoute != nil,
              let source = workspaceSelection?.selection(in: window, for: relay.origin) else { return false }
        let generation = worker.transportGeneration
        updateSelectionRelay()
        relay.paste(source.text, current: {
            current() && relayActive && generation == worker.transportGeneration
                && workspaceSelection?.selection(in: window, for: relay.origin)?.revision == source.revision
        }, finish: finish)
        return true
    }

    private func requestResize(width: Int, height: Int, scale: Int) {
        guard assistance == nil else { return }
        worker.send(["kind": "resize", "width": width, "height": height, "scale": scale], droppable: true)
    }

    private func sendWindowsSecurityKeys() {
        guard active, worker.phase == "connected" else { return }
        worker.send(["kind": "security_keys"])
    }

    private func sendManual(_ input: [String: Any], droppable: Bool) {
        if assistance != nil {
            let kind = input["kind"] as? String
            if !droppable && kind != "release_keys" && kind != "release_pointer" { stopAssistance() }
            return
        }
        worker.send(input, droppable: droppable)
    }

    private func stopAssistance(message: String = "Automatic GNOME sign-in stopped") {
        guard assistance != nil else { return }
        assistance = nil
        assistanceStatus = message
        worker.send(["kind": "cancel_assist"])
    }

    private func advanceAssistance() {
        guard var attempt = assistance else { return }
        guard active, worker.isRunning, Date.now < attempt.deadline else {
            stopAssistance()
            return
        }
        if attempt.stage == .submitted, worker.handovers > attempt.initialHandover + 1,
           worker.phase == "connected", worker.frame != nil {
            stopAssistance(message: "GNOME sign-in completed")
            return
        }
        if let generation = attempt.generation, generation != worker.transportGeneration {
            if attempt.stage == .submitted, worker.handovers > attempt.initialHandover + 1 { return }
            stopAssistance(message: "GNOME sign-in stopped because the connection changed.")
            return
        }
        guard focused, worker.handovers > attempt.initialHandover, worker.phase == "connected",
              !attempt.reading, let image = worker.frame else { return }
        attempt.reading = true
        let id = attempt.id
        let generation = worker.transportGeneration
        assistance = attempt
        Task {
            let observation = await Task.detached(priority: .utility) { GNOMEObservation.analyze(image) }.value
            guard var current = assistance, current.id == id else { return }
            current.reading = false
            assistance = current
            guard active, focused, worker.phase == "connected", generation == worker.transportGeneration else { return }
            applyObservation(observation, generation: generation)
        }
    }

    private func applyObservation(_ observation: GNOMEObservation, generation: Int) {
        guard var attempt = assistance else { return }
        if observation.field == .ambiguous {
            stopAssistance(message: "The GNOME screen could not be identified. Continue manually.")
            return
        }
        if observation.field == .unknown {
            if attempt.stage == .submitted { stopAssistance(message: "Check the remote GNOME desktop.") }
            else if attempt.confirming != nil {
                attempt.confirming = nil
                assistance = attempt
            }
            return
        }
        guard attempt.confirming == observation.field else {
            attempt.confirming = observation.field
            assistance = attempt
            return
        }
        let coordinates: [String: Any] = ["generation": generation, "x": observation.x, "y": observation.y]
        switch (attempt.stage, observation.field) {
        case (.waiting, .accounts):
            worker.send(coordinates.merging(["kind": "assist_click"]) { old, _ in old })
            attempt.stage = .accounts
        case (.waiting, .username), (.accounts, .username):
            guard let username = settings.gnomeUsername, !username.isEmpty else { stopAssistance(); return }
            worker.send(coordinates.merging(["kind": "assist", "text": username]) { old, _ in old })
            attempt.stage = .username
        case (.username, .password):
            worker.send(coordinates.merging(["kind": "assist", "text": gnomePassword]) { old, _ in old })
            attempt.stage = .submitted
        case (.waiting, .password):
            stopAssistance(message: "GNOME is asking for a password before the saved user was identified.")
            return
        default:
            return
        }
        attempt.generation = generation
        attempt.confirming = nil
        assistance = attempt
    }

    private func sendClipboard(explicitly: Bool = false) {
        guard active, assistance == nil, worker.phase == "connected",
              explicitly && settings.sharing == .manual || focused && settings.sharing.sendsAutomatically else { return }
        let board = NSPasteboard.general
        guard explicitly || clipboardCount != board.changeCount else { return }
        clipboardCount = board.changeCount
        if incomingCount == clipboardCount { return }
        if let png = board.data(forType: .png), png.count <= 16 * 1024 * 1024 {
            if explicitly { worker.send(["kind": "clipboard_send"]) }
            worker.clipboard(kind: 2, payload: png)
        } else if let string = board.string(forType: .string), string.utf8.count <= 1_048_576 {
            if explicitly { worker.send(["kind": "clipboard_send"]) }
            worker.clipboard(kind: 1, payload: Data(string.utf8))
        } else {
            worker.send(["kind": "clear_clipboard"], droppable: true)
        }
    }

    private func receiveClipboard(_ item: RDPClipboard) {
        let requested = settings.sharing == .manual && explicitReceiveUntil.map { $0 >= .now } == true
        guard active, assistance == nil, worker.phase == "connected",
              requested || focused && settings.sharing.receivesAutomatically else { return }
        if requested { explicitReceiveUntil = nil }
        let board = NSPasteboard.general
        if item.kind == 2 {
            board.clearContents()
            board.setData(item.payload, forType: .png)
        } else if let string = String(data: item.payload, encoding: .utf8) {
            board.clearContents()
            board.setString(string, forType: .string)
        }
        incomingCount = board.changeCount
        clipboardCount = board.changeCount
    }
}

extension RDPCertificateReview: Identifiable {
    var id: String { token }
}
