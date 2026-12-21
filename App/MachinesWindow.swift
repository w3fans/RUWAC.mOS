import AppKit
import SwiftUI
import UniformTypeIdentifiers

private enum WorkspaceTabPreference {
    static let compact = "mac-compact-tabs-v1"
    static let twoRows = "mac-two-tab-rows-v1"
}

private struct RDPFitAction: FocusedValueKey { typealias Value = () -> Void }
private struct UpdatedEngineAction: FocusedValueKey { typealias Value = () -> Void }
private struct AgentsMenuAction: FocusedValueKey { typealias Value = () -> Void }
private struct MachineLibraryAction: FocusedValueKey { typealias Value = () -> Void }
private struct ManageMachineLibraryAction: FocusedValueKey { typealias Value = () -> Void }
private struct SelectWorkspaceAction: FocusedValueKey { typealias Value = (Int) -> Void }
private struct SaveWorkspaceAction: FocusedValueKey { typealias Value = () -> Void }
private struct RestoreWorkspaceAction: FocusedValueKey { typealias Value = () -> Void }

extension FocusedValues {
    fileprivate var fitRemoteDesktop: (() -> Void)? {
        get { self[RDPFitAction.self] }
        set { self[RDPFitAction.self] = newValue }
    }

    fileprivate var openUpdatedEngine: (() -> Void)? {
        get { self[UpdatedEngineAction.self] }
        set { self[UpdatedEngineAction.self] = newValue }
    }

    fileprivate var openWorkspaceAgents: (() -> Void)? {
        get { self[AgentsMenuAction.self] }
        set { self[AgentsMenuAction.self] = newValue }
    }

    fileprivate var openMachineLibrary: (() -> Void)? {
        get { self[MachineLibraryAction.self] }
        set { self[MachineLibraryAction.self] = newValue }
    }

    fileprivate var manageMachineLibrary: (() -> Void)? {
        get { self[ManageMachineLibraryAction.self] }
        set { self[ManageMachineLibraryAction.self] = newValue }
    }

    fileprivate var saveWorkspace: (() -> Void)? {
        get { self[SaveWorkspaceAction.self] }
        set { self[SaveWorkspaceAction.self] = newValue }
    }

    fileprivate var restoreWorkspace: (() -> Void)? {
        get { self[RestoreWorkspaceAction.self] }
        set { self[RestoreWorkspaceAction.self] = newValue }
    }

    fileprivate var selectWorkspace: ((Int) -> Void)? {
        get { self[SelectWorkspaceAction.self] }
        set { self[SelectWorkspaceAction.self] = newValue }
    }
}

struct WorkspaceCommands: Commands {
    @AppStorage(WorkspaceTabPreference.compact) private var compactTabs = false
    @AppStorage(WorkspaceTabPreference.twoRows) private var twoTabRows = false
    @FocusedValue(\.fitRemoteDesktop) private var fitRemoteDesktop
    @FocusedValue(\.openUpdatedEngine) private var openUpdatedEngine
    @FocusedValue(\.openMachineLibrary) private var openMachines
    @FocusedValue(\.manageMachineLibrary) private var manageMachines
    @FocusedValue(\.openWorkspaceAgents) private var openAgents
    @FocusedValue(\.selectWorkspace) private var select
    @FocusedValue(\.saveWorkspace) private var saveWorkspace
    @FocusedValue(\.restoreWorkspace) private var restoreWorkspace

    var body: some Commands {
        CommandGroup(replacing: .appInfo) {
            Button("About RUWAC") {
                let info = Bundle.main
                let name = WorkspaceWindows.appDisplayName
                let build = info.object(forInfoDictionaryKey: "CFBundleVersion") as? String
                NSApp.orderFrontStandardAboutPanel(options: [
                    .applicationName: "RUWAC",
                    .applicationVersion: name.hasPrefix("RUWAC ") ? String(name.dropFirst(6)) : name,
                    .version: build.map { "Build \($0)" } ?? "",
                ])
            }
        }
        CommandGroup(after: .toolbar) {
            Button("Fit Remote Desktop to Window") { fitRemoteDesktop?() }
                .disabled(fitRemoteDesktop == nil)
        }
        CommandMenu("Machines") {
            Button("Toggle Machines Sidebar") { openMachines?() }
                .disabled(openMachines == nil)
            Button("Manage Machines…") { manageMachines?() }
                .disabled(manageMachines == nil)
            Button("Show Agents") { openAgents?() }
                .disabled(openAgents == nil)
        }
        CommandMenu("Workspace") {
            Button("Open Updated Engine") { openUpdatedEngine?() }
                .disabled(openUpdatedEngine == nil)
            Divider()
            Button("Save Workspace…") { saveWorkspace?() }.disabled(saveWorkspace == nil)
            Button("Open Saved Workspace…") { restoreWorkspace?() }.disabled(restoreWorkspace == nil)
            Divider()
            Toggle("Allow automation to change workspace focus", isOn: Binding(
                get: { WorkspaceWindows.shared.allowAutomationFocus },
                set: { WorkspaceWindows.shared.allowAutomationFocus = $0 }))
            Toggle("Allow automation to control RDP connections", isOn: Binding(
                get: { WorkspaceWindows.shared.allowAutomationRDP },
                set: { WorkspaceWindows.shared.allowAutomationRDP = $0 }))
            Toggle("Receive selection offers", isOn: Binding(
                get: { WorkspaceWindows.shared.selection.allowOffers },
                set: { WorkspaceWindows.shared.selection.allowOffers = $0 }))
            Divider()
            Button("Select Terminal Text…") {
                _ = NSApp.sendAction(#selector(WorkspaceTerminalView.selectTerminalText(_:)), to: nil, from: nil)
            }
            Divider()
            Toggle("Compact Tabs", isOn: $compactTabs)
            Toggle("Two Tab Rows", isOn: $twoTabRows)
            Divider()
            ForEach(0..<10) { index in
                Button("Select Tab \(index + 1)") { select?(index) }
                    .disabled(select == nil)
            }
        }
    }
}

struct MachinesWindow: View {
    @MainActor private static var primaryWindowClaimed = false
    @AppStorage(MachineLibraryStore.libraryKey) private var stored = Data()
    @AppStorage(MachineLibraryStore.groupsKey) private var storedGroups = Data()
    @AppStorage("mac-saved-workspaces-v1") private var savedData = Data()
    @AppStorage("mac-primary-workspace-v1") private var primaryData = Data()
    @AppStorage(WorkspaceTabPreference.compact) private var compactTabs = false
    @AppStorage(WorkspaceTabPreference.twoRows) private var twoTabRows = false
    private let checkpoint: Binding<Data?>?
    @State private var workspace: WorkspaceInventory
    private let windows: WorkspaceWindows
    @AppStorage("mac-machines-sidebar-pinned-v1") private var machinesPinned = false
    @AppStorage("mac-machines-sidebar-width-v1") private var machinesWidth = MachineSidebarPresentation.defaultWidth
    @State private var machinesSidebar = MachineSidebarPresentation()
    @State private var showMachines = false
    @State private var machineToEdit: Machine.ID?
    @State private var newRDP: Machine?
    @State private var showAgents = false
    private enum AfterAgents { case machines, quickAdd }
    @State private var afterAgents: AfterAgents?
    @State private var quickSSHMode: QuickSSHMachine.Mode?
    @State private var connectAfterQuickSave: (Machine, RemoteAgent?)?
    @State private var mapsKeys = false
    @State private var showTabHints = false
    @State private var issue: String?
    @State private var saveWorkspace = false
    @State private var restoreWorkspace = false
    @State private var workspaceName = ""
    @State private var loadedCheckpoint = false
    @State private var isPrimaryWindow = false

    init(checkpoint: Binding<Data?>) {
        let windows = WorkspaceWindows.shared
        self.init(workspace: WorkspaceInventory(selection: windows.selection), windows: windows, checkpoint: checkpoint)
    }

    init(workspace: WorkspaceInventory, windows: WorkspaceWindows, checkpoint: Binding<Data?>? = nil,
         showMachinesInitially: Bool = false) {
        _workspace = State(initialValue: workspace)
        _machinesSidebar = State(initialValue: MachineSidebarPresentation(showInitially: showMachinesInitially))
        self.windows = windows
        self.checkpoint = checkpoint
    }

    private var tabs: [WorkspaceTab] { workspace.tabs }
    private var selectedTab: WorkspaceTab.ID? {
        get { workspace.selected }
        nonmutating set { workspace.selected = newValue }
    }
    private var splitLayouts: [WorkspaceLayout] {
        get { workspace.splits }
        nonmutating set { workspace.splits = newValue }
    }

    private var savedWorkspaces: [SavedWorkspace] {
        (try? JSONDecoder().decode([SavedWorkspace].self, from: savedData)) ?? []
    }

    private var machines: [Machine] {
        (try? JSONDecoder().decode([Machine].self, from: stored)) ?? []
    }

    private var resolver: MachineGroupResolver {
        MachineGroupResolver(groups: (try? JSONDecoder().decode([MachineGroup].self, from: storedGroups)) ?? [],
                             machines: machines)
    }

    private var openMachineIDs: Set<Machine.ID> {
        Set(windows.inventories.flatMap(\.tabs).compactMap { tab in
            tab.saved.machine ?? tab.terminalRecipe?.machineID
        })
    }

    var body: some View {
        VStack(spacing: 0) {
            tabBar
            Divider()
            MachineSidebarLayout(visible: machinesVisible, pinned: machinesPinned, preferredWidth: $machinesWidth) {
                if tabs.isEmpty {
                    ContentUnavailableView {
                        Label("RUWAC", systemImage: "terminal")
                    } actions: {
                        Button("Machines", action: toggleMachines)
                            .keyboardShortcut(machinesVisible ? nil : .defaultAction)
                        Button("Sample Workspace") { append(.example) }
                    }
                } else {
                    workspaceContent
                }
            } sidebar: {
                MachineSidebar(machines: machines, pinned: machinesPinned, setPinned: {
                    machinesSidebar.show()
                    machinesPinned.toggle()
                }, close: toggleMachines, manage: manageMachines, edit: { presentMachineLibrary(editing: $0.id) },
                   favorite: { MachineLibraryStore(preferences: windows.preferences).toggleFavorite($0.id) },
                   resolve: resolver.resolve, launch: launch)
            }
        }
        .frame(minWidth: 660, minHeight: 410)
        .background {
            WorkspaceShortcutMonitor(openMachines: toggleMachines, dismissMachines: dismissMachinesOverlay,
                                     openAgents: { showAgents = true }, selectTab: selectTab,
                                     tabCount: rootLayouts.count, mapsKeys: $mapsKeys, showHints: $showTabHints)
                .frame(width: 0, height: 0)
            WorkspaceWindowRegistration(workspace: workspace, windows: windows).frame(width: 0, height: 0)
        }
        .focusedSceneValue(\.fitRemoteDesktop, fitRemoteDesktop)
        .focusedSceneValue(\.openUpdatedEngine, updatedEngineAction)
        .focusedSceneValue(\.openMachineLibrary, toggleMachines)
        .focusedSceneValue(\.manageMachineLibrary, manageMachines)
        .focusedSceneValue(\.openWorkspaceAgents) { showAgents = true }
        .focusedSceneValue(\.selectWorkspace, selectTab)
        .focusedSceneValue(\.saveWorkspace) { workspaceName = ""; saveWorkspace = true }
        .focusedSceneValue(\.restoreWorkspace) { restoreWorkspace = true }
        .onAppear {
            guard !loadedCheckpoint else { return }
            if workspace.detached || windows.scopedLaunch {
                loadedCheckpoint = true
                return
            }
            isPrimaryWindow = !Self.primaryWindowClaimed
            if isPrimaryWindow {
                Self.primaryWindowClaimed = true
                windows.setPrimary(workspace)
            }
            let saved = checkpoint?.wrappedValue ?? (isPrimaryWindow ? primaryData : Data())
            if let checkpoint = try? JSONDecoder().decode(SavedWorkspace.self, from: saved) {
                openWorkspace(checkpoint, in: workspace)
            }
            loadedCheckpoint = true
            if isPrimaryWindow {
                Task { @MainActor in windows.restoreDetached { openWorkspace($0, in: $1) } }
            }
        }
        .onChange(of: tabs.map(\.saved)) { _, _ in saveCheckpoint() }
        .onChange(of: selectedTab) { previous, _ in
            if previous != nil { dismissMachinesOverlay() }
            saveCheckpoint()
        }
        .onChange(of: splitLayouts) { _, _ in saveCheckpoint() }
        .sheet(item: $newRDP) { machine in
            MachineEditor(machine: machine, resolve: resolver.resolve) { updated, connect, _ in
                try MachineLibraryStore(preferences: windows.preferences).addQuickMachine(updated)
                newRDP = nil
                if connect {
                    launch(updated.profile.connection.usesRDP ? .remoteDesktop : .shell, machine: updated)
                }
            }
        }
        .sheet(isPresented: $showMachines) {
            MachineLibrary(machines: machines, resolver: resolver, openMachineIDs: { openMachineIDs },
                           launch: launch, initiallyEditing: machineToEdit)
        }
        .sheet(isPresented: $showAgents, onDismiss: continueAfterAgents) {
            WorkspaceAgents(machines: resolver.effectiveMachines, history: AgentSessionHistory(preferences: windows.preferences),
                            open: openAgentSession, launch: { provider, selected in
                showAgents = false
                guard let current = machines.first(where: { $0.id == selected.id }) else {
                    issue = "This machine is no longer available."
                    return
                }
                launch(.agent(provider), machine: current)
            }, addMachine: {
                afterAgents = .quickAdd
                showAgents = false
            }, manageMachines: {
                afterAgents = .machines
                showAgents = false
            })
        }
        .sheet(item: $quickSSHMode, onDismiss: connectQuickMachine) { mode in
            QuickSSHMachine(mode: mode) { machine, provider, connect in
                try MachineLibraryStore(preferences: windows.preferences).addQuickMachine(machine)
                if connect { connectAfterQuickSave = (machine, provider) }
            }
        }
        .onReceive(NotificationCenter.default.publisher(for: SSHHostShortcuts.requested)) { event in
            guard let window = workspace.window, let sender = event.object as? NSWindow, sender === window,
                  let request = event.userInfo?["request"] as? SSHHostShortcuts.Request else { return }
            runSSHShortcut(request)
        }
        .sheet(isPresented: $restoreWorkspace) {
            SavedWorkspacePicker(workspaces: savedWorkspaces, open: openSavedWorkspace)
        }
        .sheet(isPresented: $saveWorkspace) {
            VStack(alignment: .leading, spacing: 14) {
                Text("Save Workspace").font(.title2.bold())
                TextField("Workspace name", text: $workspaceName).textFieldStyle(.roundedBorder)
                HStack {
                    Spacer()
                    Button("Cancel") { saveWorkspace = false }.keyboardShortcut(.cancelAction)
                    Button("Save") { persistWorkspace() }.keyboardShortcut(.defaultAction).disabled(tabs.isEmpty)
                }
            }.padding(20).frame(width: 380)
        }
        .alert("Connection Unavailable", isPresented: Binding(get: { issue != nil }, set: { if !$0 { issue = nil } })) {
            Button("OK") { issue = nil }
        } message: { Text(issue ?? "") }
    }

    private var machinesVisible: Bool { machinesSidebar.isVisible(pinned: machinesPinned) }

    private func toggleMachines() { machinesSidebar.toggle(pinned: machinesPinned) }

    @discardableResult
    private func dismissMachinesOverlay() -> Bool {
        machinesSidebar.dismissOverlay(pinned: machinesPinned)
    }

    private func manageMachines() { presentMachineLibrary() }

    private func presentMachineLibrary(editing machine: Machine.ID? = nil) {
        dismissMachinesOverlay()
        machineToEdit = machine
        showMachines = true
    }

    private var updatedEngineAction: (() -> Void)? {
        guard !windows.scopedLaunch, !windows.openingUpdatedEngine else { return nil }
        return {
            Task { @MainActor in
                do { try await windows.openUpdatedEngine() }
                catch { issue = error.localizedDescription }
            }
        }
    }

    private var fitRemoteDesktop: (() -> Void)? {
        guard let desktop = tabs.first(where: { $0.id == selectedTab })?.state.desktop else { return nil }
        return { desktop.displayOverride = .fit }
    }

    private func openLocalTerminal() {
        do {
            _ = try LocalEngine.open()
            let launch = TerminalRecipe.localShell
            append(WorkspaceTab(title: "Terminal", icon: "terminal",
                                content: .daemonTerminal(launch, TerminalRecipe.localSessionName()),
                                terminalRecipe: .local))
        } catch { issue = error.localizedDescription }
    }

    private var tabBar: some View {
        HStack(spacing: 6) {
            Button("Machines", systemImage: "desktopcomputer", action: toggleMachines)
                .accessibilityValue(machinesVisible ? "Shown" : "Hidden")
                .help("Toggle Machines (Option-M)")
            Button("New RDP", systemImage: "display") {
                var details = MachineDetails()
                details.connection = .remoteDesktop
                newRDP = Machine(details: details)
            }
            Button("Terminal", systemImage: "terminal", action: openLocalTerminal)
                .help("New Local Terminal · Right-click for SSH hosts")
                .contextMenu {
                    SSHHostShortcutItems(shortcuts: SSHHostShortcuts(resolver.effectiveMachines), request: runSSHShortcut)
                }
            Menu {
                let hosts = machines.filter { $0.profile.connection.usesSSH }
                ForEach(hosts) { machine in
                    Button(machine.name) { launch(.files, machine: machine) }
                }
                if !hosts.isEmpty { Divider() }
                Button("Manage Machines…", action: manageMachines)
            } label: { Label("Files", systemImage: "folder") }
            .fixedSize()
            Button("Agents", systemImage: "flask") { showAgents = true }
                .help("Show Agents (Option-A)")
            Divider().frame(height: 20)
            VStack(spacing: compactTabs ? 2 : 3) {
                let roots = rootLayouts
                ForEach(WorkspaceTabRows.ranges(count: roots.count, twoRows: twoTabRows), id: \.lowerBound) { range in
                    tabRow(roots, range: range)
                }
            }
            Button { mapsKeys.toggle() } label: {
                if mapsKeys {
                    Label("Map Keys", systemImage: "keyboard")
                } else {
                    Label("Map Keys", systemImage: "keyboard").labelStyle(.iconOnly)
                }
            }
            .buttonStyle(.borderless)
            .foregroundStyle(mapsKeys ? Color.accentColor : Color.primary)
            .accessibilityValue(mapsKeys ? "On" : "Off")
            .help("Map Keys (tap Right Option)")
            if selectedLayout != nil { layoutMenu }
            if let fitRemoteDesktop {
                Button("Fit to Window", systemImage: "arrow.down.right.and.arrow.up.left", action: fitRemoteDesktop)
                    .help("Scale the remote desktop to the available space")
            }
        }
        .padding(.horizontal, 10)
        .padding(.vertical, compactTabs ? 4 : 6)
        .background(.bar)
    }

    private func tabRow(_ roots: [WorkspaceLayout], range: Range<Int>) -> some View {
        ScrollViewReader { proxy in
            ScrollView(.horizontal) {
                HStack(spacing: 3) {
                    ForEach(Array(roots.enumerated())[range], id: \.element.firstTab) { index, layout in
                        if let tab = tabs.first(where: { $0.id == layout.firstTab }) {
                            tabButton(tab, layout: layout, index: index)
                        }
                    }
                }
            }
            .scrollIndicators(.never)
            .onChange(of: selectedLayout?.firstTab, initial: true) { _, selected in
                if let selected, roots[range].contains(where: { $0.firstTab == selected }) {
                    proxy.scrollTo(selected)
                }
            }
        }
    }

    private func tabButton(_ tab: WorkspaceTab, layout: WorkspaceLayout, index: Int) -> some View {
        let isSelected = layout.tabIDs.contains { $0 == selectedTab }
        return HStack(spacing: 5) {
            Button {
                if !isSelected { selectedTab = workspace.rememberedFocus(in: layout) }
            } label: {
                HStack(spacing: 5) {
                    Text(tabKeyLabel(index)).font(.caption.monospacedDigit()).foregroundStyle(.secondary)
                        .opacity(showTabHints && !mapsKeys ? 1 : 0)
                        .accessibilityHidden(true)
                    Label(tab.title, systemImage: layout.tabIDs.count > 1 ? "rectangle.split.2x1" : tab.icon)
                        .font(compactTabs ? .caption : .callout)
                        .lineLimit(1)
                        .frame(maxWidth: compactTabs ? 124 : 172, alignment: .leading)
                }
            }
            .buttonStyle(.plain)
            .accessibilityAddTraits(isSelected ? [.isSelected] : [])
            .simultaneousGesture(DragGesture(minimumDistance: 9).onEnded { _ in
                windows.finishDrag(layout, from: workspace, at: NSEvent.mouseLocation)
            })
            Button("Close \(tab.title)", systemImage: "xmark") { close(tab.id) }
                .labelStyle(.iconOnly)
                .buttonStyle(.plain)
                .font(.caption)
        }
        .padding(.horizontal, compactTabs ? 5 : 8)
        .padding(.vertical, compactTabs ? 3 : 5)
        .background(isSelected ? Color.accentColor.opacity(0.16) : Color.clear,
                    in: RoundedRectangle(cornerRadius: 5))
        .overlay {
            RoundedRectangle(cornerRadius: 5).strokeBorder(.quaternary).allowsHitTesting(false)
        }
        .help(tab.title)
        .contextMenu { moveControls(layout) }
    }

    private var rootLayouts: [WorkspaceLayout] {
        workspace.rootLayouts
    }

    private var selectedLayout: WorkspaceLayout? {
        guard let selectedTab else { return nil }
        return rootLayouts.first { $0.tabIDs.contains(selectedTab) }
    }

    private var layoutMenu: some View {
        Menu("Split and Views", systemImage: "rectangle.split.2x1") {
            if let layout = selectedLayout {
                let others = rootLayouts.filter { $0.firstTab != layout.firstTab }
                if !others.isEmpty {
                    ForEach(WorkspaceSplitAxis.allCases) { axis in
                        Menu(axis.action) {
                            ForEach(others, id: \.firstTab) { other in
                                if let tab = tabs.first(where: { $0.id == other.firstTab }) {
                                    Button(tab.title) { join(layout, other, axis: axis) }
                                }
                            }
                        }
                    }
                }
                if layout.tabIDs.count > 1, let selectedTab {
                    Button("Separate Focused View") { removeFromSplit(selectedTab) }
                    Button("Separate All Views") { splitLayouts.removeAll { $0.firstTab == layout.firstTab } }
                    Button("Close Focused View") { close(selectedTab) }
                    Menu("Move Focused View") { moveControls(.tab(selectedTab)) }
                }
                Menu("Move Tab") { moveControls(layout) }
            }
        }
        .labelStyle(.iconOnly)
        .help("Split and Views")
    }

    private var workspaceContent: some View {
        GeometryReader { proxy in
            let bounds = CGRect(origin: .zero, size: proxy.size)
            let selected = selectedLayout
            let geometry = selected?.geometry(in: bounds) ?? WorkspaceGeometry()
            let mixed = (selected?.tabIDs.count ?? 0) > 1
            ZStack(alignment: .topLeading) {
                ForEach(tabs) { tab in
                    let visible = geometry.tabs[tab.id] != nil
                    let frame = geometry.tabs[tab.id] ?? bounds
                    VStack(spacing: 0) {
                        if mixed {
                            Button {
                                selectedTab = tab.id
                            } label: {
                                Label(tab.title, systemImage: tab.icon)
                                    .lineLimit(1).frame(maxWidth: .infinity, alignment: .leading)
                                    .padding(.horizontal, 8).padding(.vertical, 4)
                            }
                            .buttonStyle(.plain)
                            .font(.caption)
                            .background(tab.id == selectedTab ? Color.accentColor.opacity(0.16) : Color.clear)
                            .accessibilityLabel("Focus \(tab.title)")
                        }
                        WorkspacePaneAttachment(tab: tab, owner: workspace.id, active: selectedTab == tab.id)
                            .frame(maxWidth: .infinity, maxHeight: .infinity)
                            .overlay {
                                if visible && tab.id != selectedTab {
                                    Color.clear.contentShape(Rectangle()).onTapGesture { selectedTab = tab.id }
                                }
                            }
                    }
                    .frame(width: frame.width, height: frame.height, alignment: .topLeading)
                    .clipped()
                    .position(x: frame.midX, y: frame.midY)
                    .opacity(visible ? 1 : 0)
                    .allowsHitTesting(visible)
                    .accessibilityHidden(!visible)
                    .zIndex(visible ? 1 : 0)
                }
                ForEach(geometry.dividers) { divider in
                    Rectangle().fill(Color(nsColor: .separatorColor))
                        .frame(width: divider.axis == .sideBySide ? 1 : nil,
                               height: divider.axis == .stacked ? 1 : nil)
                        .frame(width: divider.frame.width, height: divider.frame.height)
                        .contentShape(Rectangle())
                        .position(x: divider.frame.midX, y: divider.frame.midY)
                        .gesture(DragGesture(minimumDistance: 0, coordinateSpace: .named("ruwac-workspace"))
                            .onChanged { value in resize(divider.id, fraction: divider.fraction(at: value.location)) })
                        .accessibilityHidden(true)
                        .zIndex(2)
                }
            }
            .frame(width: bounds.width, height: bounds.height)
            .coordinateSpace(name: "ruwac-workspace")
        }
    }

    private func join(_ first: WorkspaceLayout, _ second: WorkspaceLayout, axis: WorkspaceSplitAxis) {
        splitLayouts.removeAll { $0.firstTab == first.firstTab || $0.firstTab == second.firstTab }
        splitLayouts.append(first.joined(with: second, along: axis))
    }

    @ViewBuilder private func moveControls(_ layout: WorkspaceLayout) -> some View {
        Button("Move to New Window") { windows.detach(layout, from: workspace) }
        let destinations = windows.inventories.filter { $0 !== workspace && $0.window != nil }
        if !destinations.isEmpty {
            Menu("Move to Existing Window") {
                ForEach(destinations) { target in
                    Button(target.title) { windows.move(layout, from: workspace, to: target) }
                }
            }
        }
    }

    private func resize(_ divider: UUID, fraction: Double) {
        guard let root = selectedLayout, let index = splitLayouts.firstIndex(of: root) else { return }
        splitLayouts[index] = root.resizing(divider, to: fraction)
    }

    private func removeFromSplit(_ tab: UUID) {
        guard let index = splitLayouts.firstIndex(where: { $0.tabIDs.contains(tab) }) else { return }
        let prior = splitLayouts.remove(at: index)
        let remaining = prior.tabIDs.filter { $0 != tab }
        let replacements = Dictionary(uniqueKeysWithValues: remaining.map { ($0, $0) })
        if let layout = prior.replacingTabs(replacements), remaining.count > 1 { splitLayouts.append(layout) }
    }

    private func continueAfterAgents() {
        defer { afterAgents = nil }
        switch afterAgents {
        case .machines: manageMachines()
        case .quickAdd: quickSSHMode = .agent
        case nil: break
        }
    }

    private func connectQuickMachine() {
        guard let (machine, provider) = connectAfterQuickSave else { return }
        connectAfterQuickSave = nil
        let store = MachineLibraryStore(preferences: windows.preferences)
        guard let current = store.effectiveMachines().first(where: { $0.id == machine.id }),
              SSHHostShortcuts.currentConnection(current, matches: machine),
              provider.map(current.profile.agents.enabled.contains) ?? true else {
            issue = "The saved machine changed before connecting. Open it from Machines."
            return
        }
        launch(provider.map(MachineLibrary.Action.agent) ?? .shell, machine: current)
    }

    private func runSSHShortcut(_ request: SSHHostShortcuts.Request) {
        switch request {
        case .add:
            quickSSHMode = .terminal
        case .connect(let reviewed):
            let store = MachineLibraryStore(preferences: windows.preferences)
            guard let current = store.effectiveMachines().first(where: { $0.id == reviewed.id }),
                  SSHHostShortcuts.currentConnection(current, matches: reviewed) else {
                issue = "The saved SSH connection changed. Open the shortcut menu again."
                return
            }
            launch(.shell, machine: current)
        }
    }

    private func openAgentSession(_ match: AgentSessionHistory.Match, engine: LocalEngine) {
        showAgents = false
        let entry = match.entry
        for inventory in windows.inventories {
            if let existing = inventory.tabs.first(where: {
                $0.state.session == entry.session && $0.state.sessionSocket == entry.socket
            }) {
                inventory.selected = existing.id
                windows.show(inventory)
                return
            }
        }
        let launch = engine.launch(["attach", "--session", entry.session], socket: entry.socket, keepEnded: true)
        append(WorkspaceTab(title: match.session.name, icon: "terminal", content: .terminal(launch),
                            session: entry.session, sessionSocket: entry.socket, terminalRecipe: entry.recipe,
                            restoredLaunch: { try entry.recipe.launch(using: MachineLibraryStore().effectiveMachines()) },
                            savedEngine: match.session.isDormant ? engine : nil))
    }

    private func launch(_ action: MachineLibrary.Action, machine raw: Machine) {
        dismissMachinesOverlay()
        let machine = resolver.resolve(raw)
        do {
            switch action {
            case .workspace:
                if let tab = tabs.first(where: {
                    if case .machine(let opened, _) = $0.content { return opened.id == machine.id }
                    return false
                }) {
                    selectedTab = tab.id
                } else {
                    append(WorkspaceTab(title: machine.name, icon: "terminal", content: .machine(machine, autoLoad: true)))
                }
            case .shell:
                append(WorkspaceTab(title: machine.name, icon: "terminal",
                                    content: try .ssh(to: machine, autoConnect: true)))
            case .files:
                _ = try machine.sshArguments()
                if let tab = tabs.first(where: {
                    if case .files(let existing, _) = $0.content { return existing.id == machine.id }
                    return false
                }) {
                    selectedTab = tab.id
                } else {
                    append(WorkspaceTab(title: "\(machine.name) Files", icon: "folder",
                                        content: .files(machine, autoConnect: true)))
                }
            case .remoteDesktop:
                if let issue = machine.groupCredentials?.rdpIssue { throw DesktopError.failed(issue) }
                try machine.profile.rdp.validate()
                if let tab = tabs.first(where: {
                    if case .remoteDesktop(let opened, _) = $0.content {
                        let current = machine.profile.rdp
                        let prior = opened.profile.rdp
                        return opened.id == machine.id && current.host == prior.host && current.port == prior.port &&
                            current.username == prior.username && current.domain == prior.domain &&
                            current.serverMode == prior.serverMode
                    }
                    return false
                }) {
                    selectedTab = tab.id
                } else {
                    append(WorkspaceTab(title: machine.name, icon: "display", content: .remoteDesktop(machine, autoConnect: true)))
                }
            case .authorizeSSHKey(let command):
                append(WorkspaceTab(title: "\(machine.name) · SSH Authorization", icon: "key", content: .terminal(command)))
            case .setupRemoteRUWAC:
                let command = try TerminalLaunch.setupRemoteRUWAC(on: machine)
                append(WorkspaceTab(title: "\(machine.name) · RUWAC Setup", icon: "terminal", content: .terminal(command)))
            case .agent(let agent):
                let launch = try TerminalLaunch.agent(agent, on: machine, scripts: .bundled)
                let title = "\(machine.name) · \(agent.title)"
                append(WorkspaceTab(title: title, icon: "terminal", content: .daemonTerminal(launch, title),
                                    terminalRecipe: .agent(machine.id, agent)))
            }
            if !machine.isExample && !machine.isLocal {
                MachineLibraryStore(preferences: windows.preferences).markUsed(machine.id, usedSSH: action.usesSSH)
            }
            showMachines = false
        } catch {
            showMachines = false
            issue = error.localizedDescription
        }
    }

    private func persistWorkspace() {
        let name = workspaceName.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !name.isEmpty, Machine.singleLine(name, limit: 128), tabs.count <= 64,
              let checkpoint = workspace.checkpoint else {
            saveWorkspace = false
            issue = "Enter a workspace name and save up to 64 tabs."
            return
        }
        var rows = savedWorkspaces
        let existing = rows.firstIndex { $0.name.localizedCaseInsensitiveCompare(name) == .orderedSame }
        if existing == nil && rows.count >= 64 {
            saveWorkspace = false
            issue = "The catalog already contains 64 saved workspaces."
            return
        }
        let record = SavedWorkspace(id: existing.map { rows[$0].id } ?? UUID(), name: name,
                                    tabs: checkpoint.tabs, selected: checkpoint.selected,
                                    splitLayouts: checkpoint.splitLayouts, focusByTab: checkpoint.focusByTab)
        if let existing { rows[existing] = record } else { rows.append(record) }
        saveWorkspace = false
        guard let data = try? JSONEncoder().encode(rows), data.count <= 1_048_576 else {
            issue = "The saved workspace catalog exceeds its storage limit."
            return
        }
        savedData = data
    }

    private func openWorkspace(_ savedWorkspace: SavedWorkspace, in target: WorkspaceInventory) {
        target.apply(savedWorkspace, machines: resolver.effectiveMachines)
    }

    private func openSavedWorkspace(_ savedWorkspace: SavedWorkspace, action: SavedWorkspaceAction) {
        do {
            if action == .newWindow {
                try windows.openSavedInNewWindow(savedWorkspace, machines: resolver.effectiveMachines)
            } else {
                try windows.applySaved(savedWorkspace, to: workspace, machines: resolver.effectiveMachines, restore: action == .restore)
            }
        } catch {
            issue = error.localizedDescription
        }
    }

    private func saveCheckpoint() {
        guard !windows.scopedLaunch else { return }
        guard loadedCheckpoint else { return }
        if workspace.detached {
            windows.scheduleCheckpoint()
            return
        }
        guard let checkpoint = workspace.checkpoint else {
            checkpoint?.wrappedValue = nil
            if isPrimaryWindow { primaryData = Data() }
            return
        }
        if let data = try? JSONEncoder().encode(checkpoint) {
            self.checkpoint?.wrappedValue = data
            if isPrimaryWindow { primaryData = data }
        }
    }

    private func selectTab(_ index: Int) {
        let roots = rootLayouts
        if roots.indices.contains(index) { selectedTab = workspace.rememberedFocus(in: roots[index]) }
    }

    private func tabKeyLabel(_ index: Int) -> String {
        let digit = String((index + 1) % 10)
        if index < 10 { return digit }
        if index < 20 { return digit + digit }
        return ""
    }

    private func append(_ tab: WorkspaceTab) {
        workspace.adopt(tab)
        selectedTab = tab.id
    }

    private func close(_ id: WorkspaceTab.ID) {
        guard let index = tabs.firstIndex(where: { $0.id == id }) else { return }
        let neighbor = selectedLayout?.tabIDs.first { $0 != id }
        removeFromSplit(id)
        let closed = workspace.tabs.remove(at: index)
        closed.state.close()
        closed.inventory = nil
        if selectedTab == id {
            selectedTab = neighbor ?? (tabs.isEmpty ? nil : tabs[min(index, tabs.count - 1)].id)
        }
    }
}

struct MachineLibrary: View {
    enum Action {
        case workspace, shell, files, remoteDesktop, setupRemoteRUWAC, authorizeSSHKey(TerminalLaunch), agent(RemoteAgent)

        var usesSSH: Bool {
            if case .remoteDesktop = self { return false }
            return true
        }
    }

    @Environment(\.dismiss) private var dismiss
    @FocusState private var searchFocused: Bool
    @State private var query = ""
    @State private var filter = MachineListFilter.all
    @State private var selected: Machine.ID?
    @State private var editing: Machine?
    @State private var removing: Machine?
    @State private var chooseImport = false
    @State private var importURLs: [URL]?
    @State private var importing: RemminaImport.Selection?
    @State private var importIssue: String?
    @State private var showSSHKeyAccess = false
    @State private var showGroups = false
    @State private var credentialRecipient: Machine?
    @State private var remoteSetup: Machine?
    @State private var sshAuthorizationTarget: Machine?
    @AppStorage("mac-machine-collapsed-groups-v1") private var collapsed = ""
    @AppStorage(MachineLibraryStore.historyKey) private var historyData = Data()
    let machines: [Machine]
    let resolver: MachineGroupResolver
    let openMachineIDs: () -> Set<Machine.ID>
    let launch: (Action, Machine) -> Void
    var initiallyEditing: Machine.ID?

    private let store = MachineLibraryStore()
    private var history: MachineLibraryStore.History? {
        try? JSONDecoder().decode(MachineLibraryStore.History.self, from: historyData)
    }

    private var matches: [Machine] { filter.matching(machines, query: query) }

    private var selectedMachine: Machine? { matches.first { $0.id == selected } ?? matches.first }
    private var groups: [String] {
        Set(matches.map(\.profile.group)).sorted { $0.localizedStandardCompare($1) == .orderedAscending }
    }

    var body: some View {
        VStack(spacing: 0) {
            HStack(spacing: 10) {
                Text("Machines").font(.title2.weight(.semibold))
                Spacer()
                Button(history?.isRedo == true ? "Redo Metadata Change" : "Undo Last Metadata Change") {
                    store.undoOrRedo()
                }
                .disabled(history == nil)
                Button("Import Remmina…") { chooseImport = true }
                    .disabled(importURLs != nil)
                Button("Add Machine", systemImage: "plus") { editing = Machine() }
                Button("Done") { dismiss() }.keyboardShortcut(.cancelAction)
            }
            .padding(14)
            Divider()
            HSplitView {
                VStack(spacing: 10) {
                    TextField("Search names, groups, hosts or tags", text: $query)
                        .textFieldStyle(.roundedBorder)
                        .focused($searchFocused)
                        .onSubmit {
                            if let machine = selectedMachine { openDefault(machine) }
                        }
                    Picker("Show", selection: $filter) {
                        ForEach(MachineListFilter.allCases) { Text($0.rawValue).tag($0) }
                    }
                    .pickerStyle(.segmented)
                    .labelsHidden()
                    machineList
                }
                .padding(12)
                .frame(minWidth: 260, idealWidth: 320)
                if let machine = selectedMachine {
                    machineDetails(machine).frame(minWidth: 260, maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
                } else {
                    ContentUnavailableView(machines.isEmpty ? "No Saved Machines" : "No Matching Machines", systemImage: "server.rack")
                        .frame(minWidth: 260, maxWidth: .infinity)
                }
            }
            Divider()
            HStack {
                Button("Local Sessions") { launch(.workspace, .local) }
                Button("Sample Workspace") { launch(.workspace, .example) }
                Spacer()
                Button("Network Groups…") { showGroups = true }
                Button("Check SSH Key Access…") { showSSHKeyAccess = true }
                    .disabled(machines.isEmpty)
            }
            .padding(12)
        }
        .frame(width: 740, height: 550)
        .onAppear {
            if let initiallyEditing, let machine = machines.first(where: { $0.id == initiallyEditing }) {
                selected = machine.id
                editing = machine
            } else {
                searchFocused = true
            }
        }
        .sheet(isPresented: $showGroups) {
            MachineGroupsView(groups: resolver.groups, machines: machines, openMachineIDs: openMachineIDs, store: store)
        }
        .sheet(isPresented: $showSSHKeyAccess) {
            let targets = machines.map { SSHKeyAccess.Target(source: $0, resolve: resolver.resolve) }
                .filter { !$0.probe.host.isEmpty }
                .sorted { $0.source.name.localizedStandardCompare($1.source.name) == .orderedAscending }
            SSHKeyAccessReview(targets: targets) { additions in
                try store.addVerifiedSSH(additions)
            }
        }
        .sheet(item: $sshAuthorizationTarget) { machine in
            SSHKeyAuthorizationView(machine: machine) { review in
                guard let current = store.effectiveMachines().first(where: { $0.id == review.machine.id }) else {
                    throw DesktopError.failed("This machine is no longer available in Machines.")
                }
                launch(.authorizeSSHKey(try review.terminal(for: current)), current)
            }
        }
        .sheet(item: $credentialRecipient) { machine in
            let destinations = RemminaCredentialImport.Destination.available(for: resolver.resolve(machine))
            let sources = resolver.effectiveMachines
                .filter { (try? $0.sshArguments()) != nil }
                .sorted { $0.name.localizedStandardCompare($1.name) == .orderedAscending }
            RemminaCredentialImportView(sources: sources, destinations: destinations) { password, destination, source in
                try store.importRemminaPassword(password, for: destination, confirmedSource: source)
            }
        }
        .sheet(item: $editing) { machine in
            let existing = machines.contains { $0.id == machine.id }
            let copy: ((Machine) -> Void)? = existing ? { editing = $0 } : nil
            MachineEditor(machine: machine, resolve: resolver.resolve, copyMachine: copy) { updated, connect, forgotten in
                if existing {
                    store.edit(forgetting: forgotten) { rows in
                        if let index = rows.firstIndex(where: { $0.id == updated.id }) { rows[index] = updated }
                    }
                } else {
                    try store.addQuickMachine(updated)
                }
                selected = updated.id
                editing = nil
                if connect { openDefault(updated) }
            }
        }
        .fileImporter(isPresented: $chooseImport,
                      allowedContentTypes: [UTType(filenameExtension: "remmina", conformingTo: .plainText) ?? .plainText, .folder],
                      allowsMultipleSelection: true) { result in
            do { importURLs = try result.get() }
            catch { importIssue = error.localizedDescription }
        }
        .task(id: importURLs) {
            guard let urls = importURLs else { return }
            do {
                let review = try await Task.detached { try RemminaImport.readSelection(urls) }.value
                try Task.checkCancellation()
                importing = review
            } catch where !Task.isCancelled {
                importIssue = error.localizedDescription
            } catch {}
            if !Task.isCancelled { importURLs = nil }
        }
        .sheet(item: $importing) { preview in
            switch preview {
            case .single(let machine): importPreview(machine)
            case .batch(let batch):
                RemminaBatchImportView(batch: batch, machines: machines, groups: resolver.groups,
                                       store: store, describeEndpoint: importEndpoint) { selected = $0 }
            }
        }
        .alert("Machine Action Unavailable", isPresented: Binding(get: { importIssue != nil }, set: { if !$0 { importIssue = nil } })) {
            Button("OK") { importIssue = nil }
        } message: { Text(importIssue ?? "") }
        .confirmationDialog("Install or Update Remote RUWAC CLI?", isPresented:
            Binding(get: { remoteSetup != nil }, set: { if !$0 { remoteSetup = nil } }), presenting: remoteSetup) { reviewed in
                Button("Open Installer in Terminal") {
                    guard let current = machines.first(where: { $0.id == reviewed.id }),
                          resolver.resolve(current) == reviewed else {
                        remoteSetup = nil
                        importIssue = "This machine changed while you reviewed the installer. Open it again."
                        return
                    }
                    remoteSetup = nil
                    launch(.setupRemoteRUWAC, current)
                }
                Button("Cancel", role: .cancel) {}
            } message: { reviewed in
                Text("Install or update RUWAC on \(reviewed.name) at \(sshAddress(reviewed)). Fedora uses COPR and may prompt for sudo.")
            }
        .confirmationDialog("Remove Machine?", isPresented: Binding(get: { removing != nil }, set: { if !$0 { removing = nil } })) {
            if let removing {
                Button("Remove \(removing.name)", role: .destructive) {
                    store.edit { $0.removeAll { $0.id == removing.id } }
                }
            }
            Button("Cancel", role: .cancel) {}
        }
    }

    private var machineList: some View {
        List(selection: $selected) {
            if filter == .recent {
                ForEach(matches) { row($0) }
            } else {
                ForEach(groups, id: \.self) { group in
                    if group.isEmpty {
                        ForEach(matches.filter { $0.profile.group.isEmpty }) { row($0) }
                    } else {
                        DisclosureGroup(group, isExpanded: groupExpansion(group)) {
                            ForEach(matches.filter { $0.profile.group == group }) { row($0) }
                        }
                    }
                }
            }
        }
        .listStyle(.sidebar)
    }

    private func row(_ machine: Machine) -> some View {
        Label(machine.name, systemImage: machine.profile.favorite ? "star.fill" : "server.rack")
            .tag(machine.id)
            .onTapGesture(count: 2) { openDefault(machine) }
            .contextMenu {
                Button("Connect") { openDefault(machine) }
                Button("Edit") { editing = machine }
                Button(machine.profile.favorite ? "Remove from Favorites" : "Add to Favorites") { favorite(machine) }
                Button("Remove Machine", role: .destructive) { removing = machine }
            }
    }

    private func machineDetails(_ machine: Machine) -> some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 12) {
                HStack {
                    Text(machine.name).font(.title2.bold())
                    Spacer()
                    Button(machine.profile.favorite ? "Remove from Favorites" : "Add to Favorites",
                           systemImage: machine.profile.favorite ? "star.fill" : "star") { favorite(machine) }
                        .labelStyle(.iconOnly)
                }
                if !machine.profile.group.isEmpty { Text(machine.profile.group).foregroundStyle(.secondary) }
                if !machine.profile.tags.isEmpty { Text(machine.profile.tags.joined(separator: " • ")).foregroundStyle(.secondary) }
                let effective = resolver.resolve(machine).profile
                if let network = effective.network, !network.isEmpty { LabeledContent("Network", value: network) }
                if let gateway = effective.gateway, !gateway.isEmpty { LabeledContent("Gateway", value: gateway) }
                Divider()
                if machine.profile.connection.usesSSH {
                    VStack(alignment: .leading, spacing: 8) {
                        Label(machine.host, systemImage: "terminal").font(.headline)
                        HStack {
                            Button("SSH Terminal") { launch(.shell, machine) }
                            Button("RUWAC Sessions") { launch(.workspace, machine) }
                            Button("Files") { launch(.files, machine) }
                        }
                        Button("Authorize SSH Public Key…") { sshAuthorizationTarget = resolver.resolve(machine) }
                        Button("Install / Update Remote RUWAC CLI…") { remoteSetup = resolver.resolve(machine) }
                    }
                }
                if machine.profile.connection.usesRDP {
                    VStack(alignment: .leading, spacing: 8) {
                        Label(machine.profile.rdp.host, systemImage: "display").font(.headline)
                        Button("Remote Desktop") { launch(.remoteDesktop, machine) }
                    }
                }
                let enabled = RemoteAgent.allCases.filter(machine.profile.agents.enabled.contains)
                if machine.profile.connection.usesSSH && !enabled.isEmpty {
                    Divider()
                    Text("Remote Agents").font(.headline)
                    HStack {
                        ForEach(enabled) { agent in Button(agent.title) { launch(.agent(agent), machine) } }
                    }
                }
                Divider()
                VStack(alignment: .leading) {
                    Button("Edit Machine…") { editing = machine }
                    Button("Import Remmina Password…") { credentialRecipient = machine }
                        .disabled(RemminaCredentialImport.Destination.available(for: resolver.resolve(machine)).isEmpty)
                        .help("Import a password for an endpoint with a saved username and its own credential settings.")
                }
            }
            .padding(16)
            .frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    private func importPreview(_ preview: Machine) -> some View {
        let existing = machines.filter { RemminaImport.sameEndpoint(preview, $0) }
        return VStack(alignment: .leading, spacing: 12) {
            Text("Review Remmina Profile").font(.title2.bold())
            LabeledContent("Name", value: preview.name)
            LabeledContent("Connection", value: preview.profile.connection.rawValue)
            LabeledContent("Host", value: preview.profile.connection.usesSSH ? preview.host : preview.profile.rdp.host)
            if !preview.profile.group.isEmpty { LabeledContent("Group", value: preview.profile.group) }
            if !preview.profile.tags.isEmpty { LabeledContent("Tags", value: preview.profile.tags.joined(separator: ", ")) }
            Text("Imports connection metadata. Passwords, certificates and SSH key paths stay in their original stores.")
                .foregroundStyle(.secondary)
            HStack {
                Spacer()
                Button("Cancel") { importing = nil }.keyboardShortcut(.cancelAction)
                if existing.count == 1, let saved = existing.first {
                    Button("Update \(saved.name)") { applyImport(preview, to: saved) }.keyboardShortcut(.defaultAction)
                } else if existing.isEmpty {
                    Button("Import") { applyImport(preview, to: nil) }.keyboardShortcut(.defaultAction)
                } else {
                    Text("Multiple saved endpoints match.").foregroundStyle(.secondary)
                }
            }
        }
        .padding(20)
        .frame(width: 420)
    }

    private func importEndpoint(_ machine: Machine) -> String {
        let details = machine.profile
        let ssh = details.connection == .ssh
        let host = ssh ? machine.host : details.rdp.host
        let address = host.contains(":") ? "[\(host)]" : host
        let port = ssh ? machine.port ?? 22 : details.rdp.port ?? 3389
        let username = ssh ? machine.user : details.rdp.username
        let account = !ssh && !details.rdp.domain.isEmpty ? details.rdp.domain + "\\" + username : username
        let endpoint = account.isEmpty ? "\(address):\(port)" : "\(account)@\(address):\(port)"
        return "\(details.connection.rawValue) · \(endpoint)"
    }

    private func applyImport(_ preview: Machine, to existing: Machine?) {
        store.edit { rows in
            if let existing, let index = rows.firstIndex(where: { $0.id == existing.id }),
               RemminaImport.sameEndpoint(preview, rows[index]) {
                var details = rows[index].profile
                details.group = preview.profile.group
                details.tags = preview.profile.tags
                rows[index].name = preview.name
                rows[index].details = details
                selected = existing.id
            } else if existing == nil {
                rows.append(preview)
                selected = preview.id
            }
        }
        importing = nil
    }

    private func sshAddress(_ machine: Machine) -> String {
        let host = machine.host.contains(":") ? "[\(machine.host)]" : machine.host
        let account = machine.user.isEmpty ? "" : "\(machine.user)@"
        let port = machine.port.map { ":\($0)" } ?? ""
        return account + host + port
    }

    private func openDefault(_ machine: Machine) {
        launch(machine.profile.connection.usesSSH ? .shell : .remoteDesktop, machine)
    }

    private func favorite(_ machine: Machine) {
        store.toggleFavorite(machine.id)
    }

    private func groupExpansion(_ group: String) -> Binding<Bool> {
        Binding {
            !query.isEmpty || !collapsed.split(separator: "\n").contains(Substring(group))
        } set: { newValue in
            var groups = Set(collapsed.split(separator: "\n").map(String.init))
            if newValue { groups.remove(group) } else { groups.insert(group) }
            collapsed = groups.sorted().joined(separator: "\n")
        }
    }
}
