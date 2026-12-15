import AppKit
import SwiftUI

@MainActor @Observable
final class WorkspacePaneState {
    var active = false
    var session: String?
    var sessionSocket: String?
    var fileDirectory: String?
    var filesOpened = false
    let transfers = FileTransfers()
    let desktop: RDPWorker?
    let savedEngine: LocalEngine?
    let recipe: TerminalRecipe?
    var daemonLaunch: TerminalLaunch?
    var daemonIssue: String?
    private(set) var sshConnection: UUID?
    private(set) var terminalEnded = false
    var recoveringTerminal = false
    var recoveryIssue: String?
    @ObservationIgnored weak var selection: WorkspaceSelection?
    @ObservationIgnored private var daemonStart: Task<Void, Never>?
    @ObservationIgnored private var terminalSurface: TerminalSurface?

    init(session: String?, sessionSocket: String?, hasRemoteDesktop: Bool, savedEngine: LocalEngine? = nil,
         recipe: TerminalRecipe? = nil) {
        self.savedEngine = savedEngine
        self.recipe = recipe
        self.session = session
        self.sessionSocket = sessionSocket
        desktop = hasRemoteDesktop ? RDPWorker() : nil
    }

    var draftDestination: DraftDestination? {
        session.map { DraftDestination(localSession: $0, socket: sessionSocket) }
    }

    var engineEndpoint: String? {
        guard let sessionSocket else { return nil }
        let name = URL(filePath: sessionSocket).lastPathComponent
        return LocalEngine.isEngineEndpoint(name) ? name : nil
    }

    func close() {
        daemonStart?.cancel()
        terminalSurface?.close()
        transfers.pause()
        desktop?.close()
    }

    func terminal(for launch: TerminalLaunch) -> TerminalSurface {
        if let terminalSurface { return terminalSurface }
        let connection = sshConnection
        let surface = TerminalSurface(launch: launch, onSessionEnded: { [weak self] in
            self?.terminalEnded = true
        }, onProcessExit: { [weak self] in
            if let connection, self?.sshConnection == connection { self?.terminalEnded = true }
        })
        terminalSurface = surface
        return surface
    }

    func connectSSH() {
        terminalSurface?.close()
        terminalSurface = nil
        terminalEnded = false
        sshConnection = UUID()
    }

    func useTerminal(_ created: LocalEngine.CreatedTerminal) {
        terminalSurface?.close()
        terminalSurface = nil
        terminalEnded = false
        recoveryIssue = nil
        sessionSocket = created.socket
        session = created.session
        daemonLaunch = created.launch
        if let recipe, case .agent = recipe {
            AgentSessionHistory().remember(.init(session: created.session, socket: created.socket, recipe: recipe))
        }
    }

    func startDaemonTerminal(title: String, command: TerminalLaunch) {
        prepareTerminal {
            let engine = try LocalEngine.open()
            return try await engine.create(name: title, command: command, keepEnded: true)
        }
    }

    func reopenSavedTerminal(_ launch: TerminalLaunch) {
        guard let savedEngine, let session, let sessionSocket else { return }
        prepareTerminal {
            try await savedEngine.reopen(session, socket: sessionSocket)
            return LocalEngine.CreatedTerminal(session: session, socket: sessionSocket, launch: launch)
        }
    }

    private func prepareTerminal(_ prepare: @escaping @MainActor () async throws -> LocalEngine.CreatedTerminal) {
        guard daemonLaunch == nil, daemonStart == nil else { return }
        daemonIssue = nil
        daemonStart = Task { [weak self] in
            defer { self?.daemonStart = nil }
            do {
                let created = try await prepare()
                try Task.checkCancellation()
                self?.useTerminal(created)
            } catch where !Task.isCancelled {
                self?.daemonIssue = error.localizedDescription
            } catch {}
        }
    }
}

@MainActor
final class WorkspaceTab: Identifiable {
    enum Content {
        case machine(Machine, autoLoad: Bool)
        case terminal(TerminalLaunch)
        case daemonTerminal(TerminalLaunch, String)
        case sshTerminal(TerminalLaunch, machine: UUID, autoConnect: Bool)
        case remoteDesktop(Machine, autoConnect: Bool)
        case files(Machine, autoConnect: Bool)
        case missing

        static func ssh(to machine: Machine, autoConnect: Bool) throws -> Self {
            .sshTerminal(try .ssh(to: machine), machine: machine.id, autoConnect: autoConnect)
        }
    }

    let id: UUID
    let title: String
    let icon: String
    let content: Content
    let state: WorkspacePaneState
    let terminalRecipe: TerminalRecipe?
    let restoredLaunch: (() throws -> TerminalLaunch)?
    weak var inventory: WorkspaceInventory?
    var owner: UUID? { inventory?.id }

    private(set) weak var mountedHost: NSView?
    lazy var hostingView: NSHostingView<WorkspacePaneContent> = {
        let view = NSHostingView(rootView: WorkspacePaneContent(
            content: content, state: state, canRecreate: canRecreateTerminal,
            remoteTerminal: remoteTerminal, window: { [weak self] in self?.mountedHost?.window },
            recovery: { [weak self] action in
                Task { @MainActor [weak self] in await self?.recoverTerminal(action) }
            }))
        mountedHost = view
        return view
    }()

    init(id: UUID = UUID(), title: String, icon: String, content: Content, session: String? = nil,
         sessionSocket: String? = nil, directory: String? = nil, terminalRecipe: TerminalRecipe? = nil,
         restoredLaunch: (() throws -> TerminalLaunch)? = nil, savedEngine: LocalEngine? = nil) {
        self.id = id
        self.title = title
        self.icon = icon
        self.content = content
        self.terminalRecipe = terminalRecipe
        self.restoredLaunch = restoredLaunch
        let remote: Bool
        if case .remoteDesktop = content { remote = true } else { remote = false }
        state = WorkspacePaneState(session: session, sessionSocket: sessionSocket, hasRemoteDesktop: remote,
                                   savedEngine: savedEngine, recipe: terminalRecipe)
        state.fileDirectory = directory
        if case .sshTerminal(_, _, true) = content { state.connectSSH() }
    }

    var saved: SavedWorkspace.Tab {
        if let session = state.session {
            return .init(kind: .localSession, title: title, session: session, engineEndpoint: state.engineEndpoint,
                         terminalRecipe: terminalRecipe, id: id)
        }
        switch content {
        case .sshTerminal(_, let machine, _): return .init(kind: .sshTerminal, title: title, machine: machine, id: id)
        case .machine(let machine, _): return .init(kind: .machine, title: title, machine: machine.id, id: id)
        case .remoteDesktop(let machine, _): return .init(kind: .desktop, title: title, machine: machine.id, id: id)
        case .files(let machine, _):
            return .init(kind: .files, title: title, machine: machine.id, directory: state.fileDirectory, id: id)
        default: return .init(kind: .missing, title: title, id: id)
        }
    }

    static var example: WorkspaceTab {
        WorkspaceTab(title: Machine.example.name, icon: "terminal", content: .machine(.example, autoLoad: true))
    }
}

struct WorkspacePaneContent: View {
    let content: WorkspaceTab.Content
    let state: WorkspacePaneState
    let canRecreate: Bool
    let remoteTerminal: Bool
    let window: () -> NSWindow?
    let recovery: (EndedTerminalAction) -> Void

    var body: some View {
        Group { pane }.environment(\.workspaceSelection, state.selection)
    }

    @ViewBuilder private var pane: some View {
        switch content {
        case .machine(let machine, let autoLoad):
            DesktopWorkspace(machine: machine, active: state.active, autoLoad: autoLoad, transfers: state.transfers, window: window)
        case .terminal(let initial):
            terminalPane {
                if let launch = state.daemonLaunch ?? (state.savedEngine == nil ? initial : nil) {
                    LiveTerminal(launch: launch, active: state.active, retained: { state.terminal(for: launch) },
                                 draftDestination: state.draftDestination, allowsFileLinks: !remoteTerminal && !state.terminalEnded)
                        .id(state.session)
                } else if let issue = state.daemonIssue {
                    StatusPanel(title: "Saved Terminal Unavailable", message: issue) {
                        state.reopenSavedTerminal(initial)
                    }
                } else {
                    ProgressView("Reopening terminal…")
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                        .onAppear { if state.daemonIssue == nil { state.reopenSavedTerminal(initial) } }
                }
            }
        case .sshTerminal(let launch, _, _):
            if let connection = state.sshConnection {
                terminalPane {
                    LiveTerminal(launch: launch, active: state.active, retained: { state.terminal(for: launch) },
                                 allowsFileLinks: false)
                        .id(connection)
                }
            } else {
                ContentUnavailableView {
                    Label("SSH Disconnected", systemImage: "terminal")
                } actions: {
                    Button("Connect", action: state.connectSSH)
                }
            }
        case .daemonTerminal(let launch, let name):
            terminalPane { DaemonTerminal(title: name, command: launch, state: state) }
        case .remoteDesktop(let machine, let autoConnect):
            if let desktop = state.desktop {
                RemoteDesktopWorkspace(machine: machine, active: state.active, autoConnect: autoConnect, worker: desktop) {
                    Self.updateTrust($0, for: machine)
                }
            }
        case .files(let machine, let autoConnect):
            if autoConnect || state.filesOpened {
                FilesWorkspace(machine: machine, transfers: state.transfers, startingAt: state.fileDirectory ?? "~", window: window) {
                    state.fileDirectory = $0
                }
            } else {
                ContentUnavailableView {
                    Label("Files Disconnected", systemImage: "folder")
                } description: {
                    if let directory = state.fileDirectory { Text(directory).textSelection(.enabled) }
                } actions: {
                    Button("Connect") { state.filesOpened = true }
                }
            }
        case .missing:
            ContentUnavailableView("Saved Connection Unavailable", systemImage: "rectangle.slash")
        }
    }

    private func terminalPane(@ViewBuilder _ terminal: () -> some View) -> some View {
        VStack(spacing: 0) {
            terminal()
            if state.terminalEnded {
                EndedTerminalActions(state: state, canRecreate: canRecreate, recovery: recovery)
            }
        }
    }

    private static func updateTrust(_ trust: String?, for opened: Machine) {
        MachineLibraryStore().updateTrust(trust, for: opened)
    }
}

/// Reparent the same hosting view. Its SwiftUI state and embedded AppKit
/// terminal survive moving the pane even when the previous window is closed.
struct WorkspacePaneAttachment: NSViewRepresentable {
    let tab: WorkspaceTab
    let owner: UUID
    let active: Bool

    func makeNSView(context: Context) -> WorkspacePaneMount { WorkspacePaneMount() }

    func updateNSView(_ view: WorkspacePaneMount, context: Context) {
        view.mount(tab, owner: owner, active: active)
    }

    static func dismantleNSView(_ view: WorkspacePaneMount, coordinator: ()) {
        view.unmount()
    }
}

final class WorkspacePaneMount: NSView {
    private weak var mounted: NSView?

    func mount(_ tab: WorkspaceTab, owner: UUID, active: Bool) {
        guard tab.owner == owner else { return }
        let hostingView = tab.hostingView
        if hostingView.superview !== self {
            unmount()
            hostingView.removeFromSuperview()
            hostingView.frame = bounds
            hostingView.autoresizingMask = [.width, .height]
            addSubview(hostingView)
            mounted = hostingView
        }
        DispatchQueue.main.async { [weak self, weak tab] in
            guard let tab, let self, tab.owner == owner, tab.hostingView.superview === self else { return }
            tab.state.active = active
        }
    }

    func unmount() {
        if let mounted, mounted.superview === self { mounted.removeFromSuperview() }
        mounted = nil
    }
}

@MainActor @Observable
final class WorkspaceInventory: Identifiable {
    let id = UUID()
    let detached: Bool
    var tabs: [WorkspaceTab] = []
    var selected: UUID? {
        didSet {
            if let selected, let root = rootLayouts.first(where: { $0.tabIDs.contains(selected) }) {
                focusByTab[root.tabIdentity] = selected
                if focusByTab.count > 256 {
                    let activeTabs = Set(rootLayouts.map(\.tabIdentity))
                    focusByTab = focusByTab.filter { activeTabs.contains($0.key) }
                }
            }
        }
    }
    var splits: [WorkspaceLayout] = []
    var focusByTab: [UUID: UUID] = [:]
    @ObservationIgnored weak var window: NSWindow?
    @ObservationIgnored weak var selection: WorkspaceSelection?

    init(detached: Bool = false, selection: WorkspaceSelection? = nil) {
        self.detached = detached
        self.selection = selection
    }

    var title: String {
        if let window, !window.title.isEmpty { return window.title }
        return "RUWAC"
    }

    func adopt(_ tab: WorkspaceTab) {
        tab.inventory = self
        tab.state.selection = selection
        tabs.append(tab)
    }

    func replaceEndedView(_ previous: WorkspaceTab, with next: WorkspaceTab) {
        guard let index = tabs.firstIndex(where: { $0 === previous }) else { return }
        var ids = Dictionary(uniqueKeysWithValues: tabs.map { ($0.id, $0.id) })
        ids[previous.id] = next.id
        splits = splits.compactMap { $0.replacingTabs(ids) }
        previous.inventory = nil
        previous.state.close()
        next.inventory = self
        next.state.selection = selection
        tabs[index] = next
        selected = next.id
    }

    var rootLayouts: [WorkspaceLayout] {
        var emitted = Set<UUID>()
        return tabs.compactMap { tab in
            let layout = splits.first { $0.tabIDs.contains(tab.id) } ?? .tab(tab.id)
            return emitted.insert(layout.tabIdentity).inserted ? layout : nil
        }
    }

    func rememberedFocus(in layout: WorkspaceLayout) -> UUID {
        if let selected, layout.tabIDs.contains(selected) { return selected }
        if let prior = focusByTab[layout.tabIdentity], layout.tabIDs.contains(prior) { return prior }
        return layout.firstTab
    }

    @discardableResult
    func move(_ layout: WorkspaceLayout, to target: WorkspaceInventory) -> Bool {
        guard target !== self else { return false }
        let ids = Set(layout.tabIDs)
        let moving = layout.tabIDs.compactMap { id in tabs.first { $0.id == id } }
        guard ids.count == layout.tabIDs.count, moving.count == ids.count, !moving.isEmpty,
              target.tabs.allSatisfy({ !ids.contains($0.id) }) else { return false }
        let focus = rememberedFocus(in: layout)
        releaseViews(ids)
        for tab in moving { target.adopt(tab) }
        if moving.count > 1 { target.splits.append(layout) }
        target.selected = focus
        return true
    }

    func releaseViews(_ ids: Set<UUID>) {
        for tab in tabs where ids.contains(tab.id) {
            tab.state.active = false
            tab.inventory = nil
        }
        tabs.removeAll { ids.contains($0.id) }
        let retained = Dictionary(uniqueKeysWithValues: tabs.map { ($0.id, $0.id) })
        splits = splits.compactMap { $0.replacingTabs(retained) }.filter { $0.tabIDs.count > 1 }
        if let selected, ids.contains(selected) { self.selected = tabs.first?.id }
    }

    var checkpoint: SavedWorkspace? {
        let records = Array(tabs.lazy.map(\.saved).filter { $0.kind != .missing }.prefix(64))
        guard !records.isEmpty else { return nil }
        let retained = Dictionary(uniqueKeysWithValues: records.map { ($0.id, $0.id) })
        let layouts = splits.compactMap { $0.replacingTabs(retained) }.filter { $0.tabIDs.count > 1 }
        let focus = selected.flatMap { retained[$0] } ?? records.first?.id
        let usable = Set(records.map(\.id))
        let remembered = Dictionary(uniqueKeysWithValues: rootLayouts.compactMap { root in
            let view = rememberedFocus(in: root)
            return usable.contains(view) ? (root.tabIdentity, view) : nil
        })
        return SavedWorkspace(id: id, name: "", tabs: records, selected: focus, splitLayouts: layouts,
                              focusByTab: remembered)
    }

    func closeConnections() {
        for tab in tabs {
            tab.inventory = nil
            tab.state.close()
        }
    }
}

@MainActor @Observable
final class WorkspaceWindows {
    static let shared = WorkspaceWindows(scopedLaunch: DesktopLaunch.isScoped)
    static var appDisplayName: String {
        Bundle.main.object(forInfoDictionaryKey: "CFBundleDisplayName") as? String ?? "RUWAC"
    }
    private static let detachedKey = "mac-detached-workspaces-v1"
    private static let checkpointLimit = 1_048_576
    private(set) var inventories: [WorkspaceInventory] = []
    private(set) var openingUpdatedEngine = false
    var allowAutomationFocus = false
    var allowAutomationRDP = false
    let selection: WorkspaceSelection
    let scopedLaunch: Bool
    @ObservationIgnored private var hosted = [UUID: NSWindowController]()
    @ObservationIgnored let preferences: UserDefaults
    @ObservationIgnored private var restored = false
    @ObservationIgnored private var restoring = false
    @ObservationIgnored private var quitting = false
    @ObservationIgnored private weak var primary: WorkspaceInventory?
    @ObservationIgnored private var scheduledCheckpoint: Task<Void, Never>?

    init(preferences: UserDefaults = .standard, selection: WorkspaceSelection? = nil, scopedLaunch: Bool = false) {
        self.preferences = preferences
        self.selection = selection ?? WorkspaceSelection()
        self.scopedLaunch = scopedLaunch
    }

    struct DetachedCheckpoint: Codable {
        let workspace: SavedWorkspace
        let frame: CGRect?
    }

    func attach(_ inventory: WorkspaceInventory, to window: NSWindow) {
        inventory.window = window
        inventory.selection = selection
        for tab in inventory.tabs { tab.state.selection = selection }
        if !inventories.contains(where: { $0 === inventory }) { inventories.append(inventory) }
    }

    func close(_ inventory: WorkspaceInventory) {
        inventory.closeConnections()
        inventories.removeAll { $0 === inventory }
        hosted.removeValue(forKey: inventory.id)
        inventory.window = nil
        if inventory.detached { checkpointDetached() }
    }

    func openUpdatedEngine(using localEngine: LocalEngine? = nil) async throws {
        guard !scopedLaunch, !openingUpdatedEngine else { return }
        openingUpdatedEngine = true
        defer { openingUpdatedEngine = false }
        let engine = try localEngine ?? LocalEngine.open()
        let destination = try await engine.prepareUpdatedWorkspace()
        let current = Bundle.main.bundleURL.resolvingSymlinksInPath()
        if let pid = destination.guiPID {
            guard let application = NSRunningApplication(processIdentifier: pid),
                  !application.isTerminated,
                  application.bundleURL?.resolvingSymlinksInPath() == current else {
                throw DesktopError.failed("Could not verify the app that owns the updated workspace.")
            }
            if !application.isActive {
                if NSApp.isActive { NSApp.yieldActivation(to: application) }
                // macOS can decline foreground activation even when the verified window is open.
                _ = application.activate(from: .current, options: [.activateAllWindows])
            }
            return
        }
        let configuration = NSWorkspace.OpenConfiguration()
        configuration.createsNewApplicationInstance = true
        configuration.arguments = ["--ruwac-cli", "--socket", destination.socket, "--reuse-engine-workspace"]
        _ = try await NSWorkspace.shared.openApplication(at: current, configuration: configuration)
    }

    func open(withTitle title: String, frame: CGRect? = nil, showMachines: Bool = false) -> WorkspaceInventory {
        let inventory = WorkspaceInventory(detached: true, selection: selection)
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 1050, height: 680),
                              styleMask: [.titled, .closable, .miniaturizable, .resizable],
                              backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.title = "\(Self.appDisplayName) — \(title)"
        window.contentView = NSHostingView(rootView: MachinesWindow(workspace: inventory, windows: self,
                                                                   showMachinesInitially: showMachines))
        if let frame = Self.visibleFrame(for: frame, screens: NSScreen.screens.map(\.visibleFrame)) {
            window.setFrame(frame, display: false)
        } else {
            window.center()
        }
        hosted[inventory.id] = NSWindowController(window: window)
        attach(inventory, to: window)
        return inventory
    }

    func show(_ inventory: WorkspaceInventory) {
        inventory.window?.makeKeyAndOrderFront(nil)
    }

    func move(_ layout: WorkspaceLayout, from source: WorkspaceInventory, to target: WorkspaceInventory) {
        guard source.move(layout, to: target) else { return }
        show(target)
        if source.detached && source.tabs.isEmpty { source.window?.close() }
        checkpointDetached()
    }

    func detach(_ layout: WorkspaceLayout, from source: WorkspaceInventory, at point: CGPoint? = nil) {
        guard let tab = source.tabs.first(where: { $0.id == layout.firstTab }),
              Set(layout.tabIDs).isSubset(of: Set(source.tabs.map(\.id))) else { return }
        let frame = point.map { CGRect(x: $0.x - 160, y: $0.y - 560, width: 1050, height: 680) }
        move(layout, from: source, to: open(withTitle: tab.title, frame: frame))
    }

    func finishDrag(_ layout: WorkspaceLayout, from source: WorkspaceInventory, at point: CGPoint) {
        guard let sourceWindow = source.window else { return }
        let visible = inventories.filter { $0.window?.isVisible == true && $0.window?.frame.contains(point) == true }
        let front = NSApp.orderedWindows.lazy.compactMap { window in
            visible.first { $0.window === window }
        }.first ?? visible.last
        if let target = front, target !== source {
            move(layout, from: source, to: target)
        } else if front == nil && !sourceWindow.frame.contains(point) {
            detach(layout, from: source, at: point)
        }
    }

    func setPrimary(_ inventory: WorkspaceInventory) { primary = inventory }

    func restoreDetached(_ restore: (SavedWorkspace, WorkspaceInventory) -> Void) {
        guard !restored, !restoring else { return }
        restored = true
        restoring = true
        defer { restoring = false }
        guard let data = preferences.data(forKey: Self.detachedKey), data.count <= Self.checkpointLimit,
              let entries = try? JSONDecoder().decode([DetachedCheckpoint].self, from: data) else { return }
        for entry in entries where !entry.workspace.tabs.isEmpty {
            let target = open(withTitle: entry.workspace.tabs[0].title, frame: entry.frame)
            restore(entry.workspace, target)
            target.window?.orderFront(nil)
        }
    }

    func scheduleCheckpoint() {
        guard !scopedLaunch, !restoring, !quitting else { return }
        scheduledCheckpoint?.cancel()
        scheduledCheckpoint = Task { [weak self] in
            do { try await Task.sleep(for: .milliseconds(200)) }
            catch { return }
            self?.checkpointDetached()
        }
    }

    func checkpointDetached() {
        guard !scopedLaunch, !restoring, !quitting else { return }
        let records = inventories.compactMap { inventory -> DetachedCheckpoint? in
            guard inventory.detached, let checkpoint = inventory.checkpoint else { return nil }
            return DetachedCheckpoint(workspace: checkpoint, frame: inventory.window?.frame)
        }
        if let bytes = try? JSONEncoder().encode(records), bytes.count <= Self.checkpointLimit {
            preferences.set(bytes, forKey: Self.detachedKey)
        }
    }

    func prepareToQuit() {
        scheduledCheckpoint?.cancel()
        checkpointDetached()
        if let primary {
            let data = primary.checkpoint.flatMap { try? JSONEncoder().encode($0) } ?? Data()
            preferences.set(data, forKey: "mac-primary-workspace-v1")
        }
        quitting = true
    }

    static func visibleFrame(for saved: CGRect?, screens: [CGRect]) -> CGRect? {
        guard let saved, !saved.isEmpty, !saved.isInfinite, !saved.isNull,
              [saved.minX, saved.minY, saved.width, saved.height].allSatisfy(\.isFinite),
              let fallback = screens.first,
              let nearest = screens.max(by: { area(saved.intersection($0)) < area(saved.intersection($1)) }) else {
            return nil
        }
        let screen = saved.intersects(nearest) ? nearest : fallback
        let width = min(screen.width, max(660, saved.width))
        let height = min(screen.height, max(410, saved.height))
        if !saved.intersects(screen) {
            return CGRect(x: screen.midX - width / 2, y: screen.midY - height / 2, width: width, height: height)
        }
        return CGRect(x: min(max(saved.minX, screen.minX), screen.maxX - width),
                      y: min(max(saved.minY, screen.minY), screen.maxY - height),
                      width: width, height: height)
    }

    private static func area(_ frame: CGRect) -> CGFloat { frame.isNull ? 0 : frame.width * frame.height }
}

struct WorkspaceWindowRegistration: NSViewRepresentable {
    let workspace: WorkspaceInventory
    let windows: WorkspaceWindows
    func makeNSView(context: Context) -> WorkspaceWindowAnchor {
        let anchor = WorkspaceWindowAnchor()
        anchor.workspace = workspace
        anchor.windows = windows
        return anchor
    }
    func updateNSView(_ view: WorkspaceWindowAnchor, context: Context) {}
}

final class WorkspaceWindowAnchor: NSView {
    weak var workspace: WorkspaceInventory?
    weak var windows: WorkspaceWindows?

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        NotificationCenter.default.removeObserver(self)
        guard let workspace, let window else { return }
        NotificationCenter.default.addObserver(self, selector: #selector(closeWindow),
                                               name: NSWindow.willCloseNotification, object: window)
        if workspace.detached {
            for notification in [NSWindow.didMoveNotification, NSWindow.didEndLiveResizeNotification] {
                NotificationCenter.default.addObserver(self, selector: #selector(geometryChanged),
                                                       name: notification, object: window)
            }
        }
        DispatchQueue.main.async { [weak self, weak workspace, weak window] in
            guard let self, let workspace, let window, self.window === window else { return }
            self.windows?.attach(workspace, to: window)
        }
    }

    @objc private func closeWindow() {
        if let workspace { windows?.close(workspace) }
    }

    @objc private func geometryChanged() { windows?.scheduleCheckpoint() }
}
