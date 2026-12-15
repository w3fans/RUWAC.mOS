import AppKit
import SwiftUI
import SwiftTerm

@main
struct RuwacDesktopApp: App {
    @NSApplicationDelegateAdaptor(RuwacApplicationDelegate.self) private var delegate

    var body: some Scene {
        WindowGroup(WorkspaceWindows.appDisplayName) { WorkspaceScene() }
            .defaultSize(width: 1120, height: 720)
            .commands { WorkspaceCommands() }
        Settings { TerminalAppearanceSettings() }
    }
}

private struct WorkspaceScene: View {
    @SceneStorage("mac-window-checkpoint-v1") private var checkpoint: Data?

    var body: some View { MachinesWindow(checkpoint: $checkpoint) }
}

@MainActor
final class RuwacApplicationDelegate: NSObject, NSApplicationDelegate {
    private var workspaceSocket: WorkspaceSocket?

    func applicationDidFinishLaunching(_ notification: Notification) {
        guard NSClassFromString("XCTestCase") == nil,
              let engine = try? LocalEngine.open() else { return }
        WorkspaceWindows.shared.allowAutomationFocus = CommandLine.arguments.contains("--allow-workspace-control")
        WorkspaceWindows.shared.allowAutomationRDP = CommandLine.arguments.contains("--allow-rdp-control")
        let api = WorkspaceAPI(windows: .shared, socket: engine.socket) {
            MachineLibraryStore().effectiveMachines()
        }
        workspaceSocket = try? WorkspaceSocket(directory: engine.runtime,
                                                engineSocketName: URL(filePath: engine.socket).lastPathComponent,
                                                handler: api.handle)
        if let launch = DesktopLaunch.current {
            // A concurrent opener may already own this engine's desktop socket.
            if launch.reuseEngineWorkspace && workspaceSocket == nil {
                NSApp.terminate(nil)
                return
            }
            openCommandWorkspace(launch, engine: engine)
        }
    }

    private func openCommandWorkspace(_ launch: DesktopLaunch, engine: LocalEngine) {
        let windows = WorkspaceWindows.shared
        NSApp.setActivationPolicy(.regular)
        let workspace = windows.open(withTitle: "Local Sessions", showMachines: launch.showMachines)
        windows.show(workspace)
        NSApp.activate()
        if launch.sessions.isEmpty {
            let local = Machine.local
            let tab = WorkspaceTab(title: local.name, icon: "terminal", content: .machine(local, autoLoad: true))
            workspace.adopt(tab)
            workspace.selected = tab.id
            return
        }
        Task {
            do {
                let visible = try await engine.client.sessions(on: .local)
                let requested = launch.sessions.compactMap { id in visible.first { $0.sessionID == id } }
                guard requested.count == launch.sessions.count else {
                    throw DesktopError.failed("A requested session is no longer available on the selected engine.")
                }
                guard workspace.window != nil else { return }
                for session in requested {
                    let command = engine.launch(["attach", "--session", session.sessionID], keepEnded: true)
                    workspace.adopt(WorkspaceTab(title: session.name, icon: "terminal", content: .terminal(command),
                                                session: session.sessionID, sessionSocket: engine.socket))
                }
                workspace.selected = workspace.tabs.first?.id
            } catch {
                guard let window = workspace.window else { return }
                let alert = NSAlert(error: error)
                alert.beginSheetModal(for: window, completionHandler: nil)
            }
        }
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
        DesktopLaunch.isScoped
    }

    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        WorkspaceWindows.shared.prepareToQuit()
        workspaceSocket = nil
        return .terminateNow
    }
}

struct DesktopWorkspace: View {
    private enum Page: String, CaseIterable { case sessions = "Sessions", files = "Files", web = "Web Preview" }
    let machine: Machine
    var active = true
    var autoLoad = true
    let transfers: FileTransfers
    let window: () -> NSWindow?
    @State private var manuallyOpened = false
    @State private var page = Page.sessions

    var body: some View {
        VStack(spacing: 0) {
            HStack(spacing: 14) {
                VStack(alignment: .leading, spacing: 3) {
                    Text(machine.name).font(.headline)
                    Text(machine.isExample ? "Local sample" : machine.isLocal ? "This Mac" : machine.host)
                        .font(.caption).foregroundStyle(.secondary)
                }
                Spacer()
                if ready, !machine.isExample && !machine.isLocal {
                    Picker("Workspace", selection: $page) {
                        ForEach(Page.allCases, id: \.self) { Text($0.rawValue) }
                    }.pickerStyle(.segmented).labelsHidden().fixedSize()
                }
            }.padding(12)
            Divider()
            if ready {
                switch page {
                case .sessions:
                    if machine.isLocal {
                        if let engine = try? LocalEngine.open() {
                            SessionWorkspace(machine: machine, client: engine.client, localEngine: engine)
                        } else {
                            ContentUnavailableView("Local Engine Unavailable", systemImage: "terminal")
                        }
                    } else {
                        SessionWorkspace(machine: machine, client: DesktopClient(command: SSHCommand().authenticated(for: machine)))
                    }
                case .files: FilesWorkspace(machine: machine, transfers: transfers, window: window)
                case .web: PreviewWorkspace(machine: machine)
                }
            } else {
                ContentUnavailableView {
                    Label("SSH Workspace Disconnected", systemImage: "terminal")
                } actions: {
                    Button("Connect") { manuallyOpened = true }
                }
            }
        }
    }

    private var ready: Bool { autoLoad || manuallyOpened }
}

private struct SessionWorkspace: View {
    let machine: Machine
    let client: DesktopClient
    var localEngine: LocalEngine?
    @State private var sessions: [DesktopSession] = []
    @State private var session: DesktopSession?
    @State private var pane: PaneRoute?
    @State private var unavailable = 0
    @State private var refresh = 0
    @State private var paneRefresh = 0
    @State private var issue: String?
    @State private var loading = true
    @State private var name = ""
    @State private var controllerSized = false
    @State private var showCreate = false
    @State private var confirmWindow = false
    @State private var actionIssue: String?
    @State private var writing = false

    var body: some View {
        HSplitView {
            VStack(spacing: 0) {
                HStack {
                    Text("Sessions").font(.headline)
                    Spacer()
                    Button("Refresh Sessions", systemImage: "arrow.clockwise") { refresh += 1 }
                        .labelStyle(.iconOnly).help("Refresh sessions")
                    if !machine.isExample {
                        Button("New Session", systemImage: "plus") {
                            name = ""
                            controllerSized = false
                            showCreate = true
                        }.labelStyle(.iconOnly).help("New session").disabled(writing)
                    }
                }.padding(12)
                if unavailable > 0, !loading, issue == nil {
                    Label("Some sessions are unavailable", systemImage: "exclamationmark.circle")
                        .font(.caption).foregroundStyle(.secondary).padding(.horizontal, 12)
                }
                if loading {
                    ProgressView("Loading sessions…").frame(maxWidth: .infinity, maxHeight: .infinity)
                } else if let issue {
                    StatusPanel(title: "Connection Failed", message: issue) { refresh += 1 }
                } else if sessions.isEmpty {
                    ContentUnavailableView("No Sessions", systemImage: "rectangle.stack")
                } else {
                    List(sessions, selection: $session) { row in
                        VStack(alignment: .leading, spacing: 3) {
                            Text(row.name.isEmpty ? row.sessionID : row.name)
                            if row.isDormant {
                                Label("Saved history", systemImage: "archivebox").font(.caption).foregroundStyle(.secondary)
                            }
                            if let engine = row.engine {
                                Text("Engine \(engine)").font(.caption).foregroundStyle(.secondary)
                            }
                            if row.usesControllerSizing {
                                Text("Controller-owned sizing").font(.caption).foregroundStyle(.secondary)
                            }
                        }.tag(row)
                    }.frame(minHeight: 100, idealHeight: 175, maxHeight: 240)
                    Divider()
                    if let session, !session.isDormant {
                        HStack {
                            Text("Windows").font(.headline)
                            Spacer()
                            Button("Refresh Windows", systemImage: "arrow.clockwise") { paneRefresh += 1 }
                                .labelStyle(.iconOnly).help("Refresh windows")
                            if !machine.isExample {
                                Button("New Window", systemImage: "macwindow.badge.plus") { confirmWindow = true }
                                    .labelStyle(.iconOnly)
                                    .help(session.usesControllerSizing ?
                                          "Use the controller’s terminal to open a window in this session." : "New terminal window")
                                    .disabled(writing || session.usesControllerSizing)
                            }
                        }.padding(12)
                        PaneList(machine: machine, session: session, client: client, selection: $pane)
                            .id(PaneLoadKey(session: session.id, refresh: paneRefresh))
                    }
                }
            }.frame(minWidth: 150, idealWidth: 245, maxWidth: 375)

            if let session, session.isDormant, let localEngine {
                ContentUnavailableView {
                    Label("Saved Terminal History", systemImage: "archivebox")
                } description: {
                    Text(session.name.isEmpty ? session.sessionID : session.name)
                } actions: {
                    Button("Open Saved History") { Task { await openHistory(session, engine: localEngine) } }
                        .disabled(writing)
                }
            } else if let pane, pane.session.id == session?.id {
                PaneDetail(machine: machine, route: pane, client: client).id(pane)
            } else {
                ContentUnavailableView("Choose a Terminal", systemImage: "terminal")
            }
        }
        .task(id: refresh) { await loadSessions() }
        .onChange(of: session) { _, _ in pane = nil }
        .sheet(isPresented: $showCreate) {
            VStack(alignment: .leading, spacing: 12) {
                Text("New RUWAC Session").font(.title2.bold())
                TextField("Session name", text: $name)
                Toggle("Controller-owned sizing", isOn: $controllerSized)
                if controllerSized {
                    Text("New attachments start as viewers. One attached terminal can take control of the shared grid.")
                        .font(.callout).foregroundStyle(.secondary)
                }
                HStack {
                    Spacer()
                    Button("Cancel") { showCreate = false }
                    Button("Create") {
                        let title = name.trimmingCharacters(in: .whitespacesAndNewlines)
                        let sizing: TerminalSizingPolicy = controllerSized ? .controllerOwned : .legacy
                        showCreate = false
                        Task { await create(name: title, session: nil, sizePolicy: sizing) }
                    }.keyboardShortcut(.defaultAction).disabled(name.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                }
            }.padding(22).frame(width: 385)
        }
        .confirmationDialog("Start a new shell in this RUWAC session?", isPresented: $confirmWindow, titleVisibility: .visible) {
            if let session { Button("New Window") { Task { await create(name: nil, session: session) } } }
        }
        .alert("RUWAC Action Failed", isPresented: Binding(get: { actionIssue != nil }, set: { if !$0 { actionIssue = nil } })) {
            Button("OK") { actionIssue = nil }
        } message: { Text(actionIssue ?? "") }
    }

    private func loadSessions() async {
        loading = true
        issue = nil
        do {
            let catalog: LocalEngine.SessionCatalog
            if let localEngine {
                catalog = try await localEngine.sessionCatalog()
            } else {
                catalog = LocalEngine.SessionCatalog(sessions: try await client.sessions(on: machine), unavailable: 0)
            }
            try Task.checkCancellation()
            unavailable = catalog.unavailable
            sessions = catalog.sessions
            session = sessions.first(where: { $0.id == session?.id }) ?? sessions.first
        } catch where !Task.isCancelled { issue = error.localizedDescription }
        catch { return }
        loading = false
    }

    private func openHistory(_ session: DesktopSession, engine: LocalEngine) async {
        guard !writing, let socket = session.socket else { return }
        writing = true
        defer { writing = false }
        do {
            try await engine.reopen(session.sessionID, socket: socket)
            refresh += 1
        } catch {
            actionIssue = error.localizedDescription
        }
    }

    private func create(name: String?, session: DesktopSession?, sizePolicy: TerminalSizingPolicy = .legacy) async {
        guard !writing else { return }
        writing = true
        defer { writing = false }
        do {
            if let name {
                if let localEngine {
                    _ = try await localEngine.createSession(named: name, sizePolicy: sizePolicy)
                } else {
                    try await client.createSession(named: name, on: machine, sizePolicy: sizePolicy)
                }
                refresh += 1
            }
            if let session { try await client.createWindow(in: session, on: machine); paneRefresh += 1 }
        } catch { actionIssue = error.localizedDescription }
    }
}

private struct PaneLoadKey: Hashable { let session: String; let refresh: Int }

private struct PaneList: View {
    let machine: Machine
    let session: DesktopSession
    let client: DesktopClient
    @Binding var selection: PaneRoute?
    @State private var rows: [PaneRoute]?
    @State private var issue: String?
    @State private var attempt = 0

    var body: some View {
        Group {
            if let issue {
                StatusPanel(title: "Windows Unavailable", message: issue) { attempt += 1 }
            } else if let rows {
                if rows.isEmpty { ContentUnavailableView("No Terminals", systemImage: "terminal") }
                else {
                    List(rows, selection: $selection) { route in
                        Label {
                            VStack(alignment: .leading, spacing: 3) {
                                Text(route.window.name.isEmpty ? "Terminal" : route.window.name)
                                let index = route.window.panes.firstIndex(of: route.pane.id) ?? 0
                                Text(route.pane.ended ? "Ended · saved output" : "Pane \(index + 1)")
                                    .font(.caption).foregroundStyle(.secondary)
                            }
                        } icon: { Image(systemName: route.pane.ended ? "archivebox" : "terminal") }
                            .tag(route)
                    }
                }
            } else { ProgressView("Loading windows…").frame(maxWidth: .infinity, maxHeight: .infinity) }
        }
        .task(id: attempt) {
            issue = nil
            do {
                let found = try await client.panes(in: session, on: machine)
                try Task.checkCancellation()
                rows = found
                selection = found.first(where: { $0.pane.id == selection?.pane.id }) ?? found.first
            } catch where !Task.isCancelled { issue = error.localizedDescription }
            catch {}
        }
    }
}

private struct PaneDetail: View {
    let machine: Machine
    let route: PaneRoute
    let client: DesktopClient
    @State private var loading = true
    @State private var capture: DesktopCapture?
    @State private var issue: String?
    @State private var arguments: [String]?
    @State private var refresh = 0
    @State private var sizing: TerminalSizingStatus?
    @State private var sizingRefresh = 0
    @State private var showSizingCommands = false
    @State private var sizingControl = TerminalSizingControl()

    var body: some View {
        VStack(spacing: 0) {
            HStack {
                VStack(alignment: .leading, spacing: 4) {
                    Text(route.window.name).font(.headline)
                        .lineLimit(1)
                    Text(arguments != nil ? (route.session.usesControllerSizing ? "Shared terminal" : "Non-sizing terminal")
                         : capture?.ended == true ? "Saved output" : "Read-only snapshot")
                        .font(.caption).foregroundStyle(.secondary)
                }
                Spacer()
                if arguments != nil {
                    if route.session.usesControllerSizing, machine.isLocal {
                        Button("Sizing Control…") { sizingControl.open() }.disabled(!sizingControl.isReady)
                    } else if route.session.usesControllerSizing {
                        Button("Sizing Commands…") { showSizingCommands.toggle() }
                            .popover(isPresented: $showSizingCommands, arrowEdge: .bottom) {
                                VStack(alignment: .leading, spacing: 8) {
                                    Text("Open the RUWAC command prompt with Control-A, then : by default.")
                                    Text("size claim").monospaced()
                                    Text("size takeover").monospaced()
                                    Text("size release").monospaced()
                                }.padding(14).frame(width: 290)
                            }
                    }
                    Button("Detach") { arguments = nil; refresh += 1; sizingRefresh += 1 }
                } else {
                    Button("Refresh", systemImage: "arrow.clockwise") { refresh += 1; sizingRefresh += 1 }
                        .labelStyle(.iconOnly).help("Refresh snapshot")
                    if !machine.isExample, capture?.ended == false, issue == nil {
                        Button("Open Window Terminal", systemImage: "terminal") {
                            do { arguments = try client.terminalArguments(for: route, on: machine) }
                            catch { issue = error.localizedDescription }
                        }
                        .labelStyle(.iconOnly)
                        .help("Open Window Terminal")
                    }
                }
            }.padding(14)
            if route.session.usesControllerSizing, arguments == nil {
                HStack {
                    if let sizing {
                        Text("Shared grid \(sizing.cols) × \(sizing.rows)")
                        Text(sizing.controllerPresent ? "Controller connected" : "No controller")
                    } else {
                        Text("Shared grid unavailable")
                    }
                    Spacer()
                    Button("Refresh Shared Grid", systemImage: "arrow.clockwise") { sizingRefresh += 1 }
                        .labelStyle(.iconOnly).help("Refresh shared grid")
                }.font(.caption).foregroundStyle(.secondary).padding([.horizontal, .bottom], 14)
            }
            Divider()
            if let arguments {
                if machine.isLocal, let engine = try? LocalEngine.open() {
                    LiveTerminal(launch: engine.launch(arguments, socket: route.session.socket,
                                                       sizingControl: route.session.usesControllerSizing),
                                 draftDestination: DraftDestination(route, on: machine),
                                 sizingControl: route.session.usesControllerSizing ? sizingControl : nil,
                                 allowsFileLinks: true)
                } else {
                    LiveTerminal(launch: TerminalLaunch.authenticated(arguments, on: machine),
                                 draftDestination: DraftDestination(route, on: machine))
                }
            } else if loading {
                ProgressView("Fetching snapshot…").frame(maxWidth: .infinity, maxHeight: .infinity)
            } else if let issue {
                StatusPanel(title: "Snapshot Unavailable", message: issue) { refresh += 1 }
            } else if let capture {
                if capture.text.isEmpty { ContentUnavailableView("No Output", systemImage: "terminal") }
                else {
                    ScrollView([.vertical, .horizontal]) {
                        Text(verbatim: capture.text).font(.system(.body, design: .monospaced))
                            .textSelection(.enabled).padding(16)
                    }.frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
                }
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .task(id: refresh) {
            loading = true
            issue = nil
            do { capture = try await client.capture(route, on: machine) }
            catch where !Task.isCancelled { issue = error.localizedDescription }
            catch { return }
            loading = false
        }
        .task(id: arguments == nil ? sizingRefresh : nil) {
            guard route.session.usesControllerSizing, arguments == nil else { return }
            let status = try? await client.sizingStatus(for: route.session, on: machine)
            if !Task.isCancelled { sizing = status }
        }
    }
}

struct LiveTerminal: NSViewRepresentable {
    @Environment(\.workspaceSelection) private var workspaceSelection
    @AppStorage(TerminalAppearance.fontKey) private var family = ""
    @AppStorage(TerminalAppearance.sizeKey) private var size = TerminalAppearance.defaultSize
    @AppStorage(TerminalAppearance.spacingKey) private var spacing = 100
    @AppStorage(TerminalAppearance.paletteKey) private var palette = TerminalAppearance.Palette.standard
    @AppStorage(TerminalAppearance.vividKey) private var vivid = true
    let launch: TerminalLaunch
    var active = true
    var retained: (() -> TerminalSurface)?
    var draftDestination: DraftDestination?
    var sizingControl: TerminalSizingControl?
    var allowsFileLinks = true

    func makeNSView(context: Context) -> TerminalMount { TerminalMount() }

    func updateNSView(_ mount: TerminalMount, context: Context) {
        if mount.surface == nil {
            mount.attach(retained?() ?? TerminalSurface(launch: launch, sizingControl: sizingControl), owned: retained == nil)
        }
        if let view = mount.surface?.view, view.superview === mount {
            view.applyAppearance(family: family, size: size, spacing: spacing, palette: palette, vivid: vivid)
            view.workspaceSelection = workspaceSelection
            view.draftDestination = draftDestination
            view.fileLinksAllowed = active && allowsFileLinks && !launch.isSSH
            if !active { view.cancelAttachment(); view.cancelLink() }
        }
        mount.setActive(active)
    }

    static func dismantleNSView(_ mount: TerminalMount, coordinator: ()) { mount.detach() }
}

@MainActor @Observable
final class TerminalSizingControl {
    @ObservationIgnored private weak var view: WorkspaceTerminalView?
    private(set) var isReady = false

    func bind(_ view: WorkspaceTerminalView) {
        self.view = view
        view.sizingControl = self
    }

    func markReady(_ view: WorkspaceTerminalView) {
        if self.view === view { isReady = true }
    }

    func detach(_ view: WorkspaceTerminalView) {
        guard self.view === view else { return }
        self.view = nil
        view.sizingControl = nil
        isReady = false
    }

    func open() {
        guard isReady, let view, view.process.running, let window = view.window,
              window.makeFirstResponder(view) else { return }
        view.send(data: Array("\u{1b}]7779;sizing-menu\u{7}".utf8)[...])
    }
}

@MainActor
final class TerminalSurface {
    let view = WorkspaceTerminalView(frame: .zero)
    private let coordinator = TerminalCoordinator()

    init(launch: TerminalLaunch, sizingControl: TerminalSizingControl? = nil,
         onSessionEnded: (() -> Void)? = nil, onProcessExit: (() -> Void)? = nil) {
        coordinator.view = view
        view.terminalDelegate = coordinator
        view.onProcessExit = onProcessExit
        sizingControl?.bind(view)
        let engineCopy = launch.arguments.contains("RUWAC_DESKTOP_COPY=1")
        if engineCopy || sizingControl != nil {
            view.enableDesktopControls(copy: engineCopy)
        }
        if let onSessionEnded, launch.arguments.contains("RUWAC_DESKTOP_KEEP_ENDED=1") {
            view.getTerminal().registerOscHandler(code: 7780) { message in
                if message.elementsEqual("session-ended".utf8) { onSessionEnded() }
            }
        }
        view.startProcess(executable: launch.executable, args: launch.arguments)
    }

    func close() {
        view.sizingControl?.detach(view)
        view.cancelAttachment()
        view.cancelLink()
        if view.process.running { view.terminate() }
    }
}

/// SwiftUI can rebuild the mount when an AppKit workspace window changes.
/// The workspace owns the terminal and moves its native view between mounts.
final class TerminalMount: NSView {
    private(set) var surface: TerminalSurface?
    private var owned = false
    private var active = false

    func attach(_ surface: TerminalSurface, owned: Bool) {
        self.surface = surface
        self.owned = owned
        let view = surface.view
        view.removeFromSuperview()
        view.frame = bounds
        view.autoresizingMask = [.width, .height]
        addSubview(view)
    }

    func setActive(_ active: Bool) {
        guard self.active != active else { return }
        self.active = active
        if active { focusWhenMounted() }
    }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        if active { focusWhenMounted() }
    }

    private func focusWhenMounted() {
        DispatchQueue.main.async { [weak self] in
            guard let self, self.active, let view = self.surface?.view, view.superview === self else { return }
            self.window?.makeFirstResponder(view)
        }
    }

    func detach() {
        if let surface, surface.view.superview === self { surface.view.removeFromSuperview() }
        if owned { surface?.close() }
        surface = nil
    }
}

@MainActor
final class TerminalCoordinator: @preconcurrency TerminalViewDelegate {
    weak var view: WorkspaceTerminalView?

    func sizeChanged(source: TerminalView, newCols: Int, newRows: Int) {
        view?.sizeChanged(source: source, newCols: newCols, newRows: newRows)
    }

    func send(source: TerminalView, data: ArraySlice<UInt8>) { view?.send(source: source, data: data) }
    func setTerminalTitle(source: TerminalView, title: String) {}
    func hostCurrentDirectoryUpdate(source: TerminalView, directory: String?) {}
    func scrolled(source: TerminalView, position: Double) {}
    func bell(source: TerminalView) {}
    func clipboardCopy(source: TerminalView, content: Data) {}
    func clipboardRead(source: TerminalView) -> Data? { nil }
    func iTermContent(source: TerminalView, content: ArraySlice<UInt8>) {}
    func rangeChanged(source: TerminalView, startY: Int, endY: Int) {}

    func requestOpenLink(source: TerminalView, link: String, params: [String: String]) {
        view?.openVisibleLink(link)
    }
}

struct StatusPanel: View {
    let title: String
    let message: String
    let retry: () -> Void

    var body: some View {
        ContentUnavailableView {
            Label(title, systemImage: "exclamationmark.circle")
        } description: { Text(message).textSelection(.enabled) }
        actions: { Button("Retry", action: retry) }
    }
}
