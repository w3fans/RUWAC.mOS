import Foundation

@MainActor
extension WorkspaceInventory {
    @discardableResult
    func apply(_ savedWorkspace: SavedWorkspace, machines: [Machine], regroup: Bool = false, preserveSelection: Bool = false,
               reusing: [UUID: WorkspaceTab]? = nil, reservedViewIDs: Set<UUID> = [], freshSplitIDs: Bool = false,
               localEngine: LocalEngine? = nil) -> [UUID: UUID] {
        let previous = selected
        let existing = reusing ?? Self.existingViews(for: savedWorkspace.tabs, in: tabs)
        var replacements: [UUID: UUID] = [:]
        for record in savedWorkspace.tabs.prefix(64) {
            if let tab = existing[record.id] {
                if tab.owner != id { adopt(tab) }
                replacements[record.id] = tab.id
                if record.id == savedWorkspace.selected { selected = tab.id }
                continue
            }
            let content: WorkspaceTab.Content
            var sessionSocket: String?
            var savedEngine: LocalEngine?
            if record.kind == .localSession, let session = record.session,
               Machine.syntax(session, #"\Asession_[a-f0-9]{32}\z"#),
               let engine = localEngine ?? (try? LocalEngine.open()),
               let socket = try? engine.socket(for: record.engineEndpoint) {
                sessionSocket = socket
                savedEngine = engine
                content = .terminal(engine.launch(["attach", "--session", session], socket: socket, keepEnded: true))
            } else if let identifier = record.machine,
                      let machine = ([Machine.local, Machine.example] + machines).first(where: { $0.id == identifier }) {
                switch record.kind {
                case .desktop: content = .remoteDesktop(machine, autoConnect: false)
                case .sshTerminal: content = (try? .ssh(to: machine, autoConnect: false)) ?? .missing
                case .files: content = .files(machine, autoConnect: false)
                default: content = .machine(machine, autoLoad: machine.isLocal || machine.isExample)
                }
            } else {
                content = .missing
            }
            let identifier = reservedViewIDs.contains(record.id) || tabs.contains { $0.id == record.id } ? UUID() : record.id
            let icon = record.kind == .desktop ? "display" : record.kind == .files ? "folder" : "terminal"
            let recipe = record.kind == .localSession ? record.terminalRecipe : nil
            let tab = WorkspaceTab(id: identifier, title: record.title, icon: icon,
                                   content: content, session: record.session, sessionSocket: sessionSocket,
                                   directory: record.directory, terminalRecipe: recipe,
                                   restoredLaunch: recipe.map { recipe in { try recipe.launch(using: machines) } },
                                   savedEngine: savedEngine)
            adopt(tab)
            replacements[record.id] = tab.id
            if selected == nil || record.id == savedWorkspace.selected { selected = tab.id }
        }
        if regroup {
            let wanted = Set(replacements.values)
            let retained = Dictionary(uniqueKeysWithValues: tabs.filter { !wanted.contains($0.id) }.map { ($0.id, $0.id) })
            let restoredRoots = Set(savedWorkspace.splitLayouts?.map(\.tabIdentity) ?? [])
            splits = splits.compactMap {
                $0.replacingTabs(retained, freshSplitIDs: restoredRoots.contains($0.tabIdentity))
            }.filter { $0.tabIDs.count > 1 }
        }
        var assigned = Set(splits.flatMap(\.tabIDs))
        var restoredFocus: [UUID: UUID] = [:]
        for saved in savedWorkspace.splitLayouts ?? [] {
            guard let layout = saved.replacingTabs(replacements, freshSplitIDs: freshSplitIDs) else { continue }
            let ids = Set(layout.tabIDs)
            guard ids.count > 1, ids.count == layout.tabIDs.count, assigned.isDisjoint(with: ids) else { continue }
            splits.append(layout)
            assigned.formUnion(ids)
            if let old = savedWorkspace.focusByTab?[saved.tabIdentity], let view = replacements[old], ids.contains(view) {
                restoredFocus[layout.tabIdentity] = view
            }
        }
        for root in rootLayouts {
            if let view = restoredFocus[root.tabIdentity] {
                focusByTab[root.tabIdentity] = view
            } else if let old = savedWorkspace.focusByTab?[root.tabIdentity],
               let replacement = replacements[old], root.tabIDs.contains(replacement) {
                focusByTab[root.tabIdentity] = replacement
            }
        }
        if preserveSelection, let previous { selected = previous }
        else if let current = selected { selected = current }
        return replacements
    }

    static func existingViews(for records: [SavedWorkspace.Tab], in tabs: [WorkspaceTab]) -> [UUID: WorkspaceTab] {
        var matches: [UUID: WorkspaceTab] = [:]
        var used: Set<UUID> = []
        for record in records {
            if let exact = tabs.first(where: { tab in
                guard tab.id == record.id else { return false }
                let current = tab.saved
                return current.kind == record.kind && current.session == record.session && current.machine == record.machine
                    && current.engineEndpoint == record.engineEndpoint
            }) {
                matches[record.id] = exact
                used.insert(exact.id)
            }
        }
        for record in records where matches[record.id] == nil && record.kind == .localSession {
            if let session = record.session,
               let alias = tabs.first(where: {
                   $0.state.session == session && $0.state.engineEndpoint == record.engineEndpoint && !used.contains($0.id)
               }) {
                matches[record.id] = alias
                used.insert(alias.id)
            }
        }
        return matches
    }

}

@MainActor
extension WorkspaceWindows {
    @discardableResult
    func openSavedInNewWindow(_ saved: SavedWorkspace, machines: [Machine]) throws(SavedWorkspace.OpenError) -> WorkspaceInventory {
        try saved.validateForOpening()
        let sources = inventories
        let moving = WorkspaceInventory.existingViews(for: saved.tabs, in: sources.flatMap(\.tabs))
        let claimed = Set(moving.values.map(\.id))
        let reservedViewIDs = Set(sources.flatMap(\.tabs).map(\.id))
        let target = open(withTitle: saved.name)
        for source in sources where source.tabs.contains(where: { claimed.contains($0.id) }) {
            source.releaseViews(claimed)
            if source.detached && source.tabs.isEmpty { source.window?.close() }
        }
        target.apply(saved, machines: machines, reusing: moving, reservedViewIDs: reservedViewIDs, freshSplitIDs: true)
        show(target)
        checkpointDetached()
        return target
    }

    struct SavedLayoutChange {
        var opened: [UUID]
        var preserved: [UUID]
        var aliases: [UUID: UUID]
        var additionalViews: Int
    }

    @discardableResult
    func applySaved(_ saved: SavedWorkspace, to target: WorkspaceInventory, machines: [Machine],
                    restore: Bool) throws(SavedWorkspace.OpenError) -> SavedLayoutChange {
        try saved.validateForOpening()
        let otherWindows = inventories.filter { $0 !== target }
        let otherViews = otherWindows.flatMap(\.tabs)
        let live = WorkspaceInventory.existingViews(for: saved.tabs, in: target.tabs)
        let otherLive = WorkspaceInventory.existingViews(for: saved.tabs, in: otherViews)
        let targetIDs = Set(target.tabs.map(\.id))
        let otherViewIDs = Set(otherViews.map(\.id))
        guard saved.tabs.allSatisfy({ record in
            if targetIDs.contains(record.id) { return live[record.id]?.id == record.id }
            return live[record.id] != nil || otherLive[record.id] == nil
        }) else { throw .conflict }

        let originalRoots = target.rootLayouts
        let original = Set(originalRoots.map(\.tabIdentity))
        let otherRoots = Set(otherWindows.flatMap(\.rootLayouts).map(\.tabIdentity))
        let wanted = saved.roots
        var toOpen: [WorkspaceLayout] = []
        var preserved: [UUID] = []
        for root in wanted {
            let liveCount = root.tabIDs.filter { live[$0] != nil }.count
            if restore || liveCount == 0 {
                if !restore && original.contains(root.tabIdentity) { throw .conflict }
                toOpen.append(root)
            } else if liveCount == root.tabIDs.count {
                preserved.append(root.tabIdentity)
            } else {
                throw .incompleteTab
            }
        }
        let toOpenIDs = Set(toOpen.flatMap(\.tabIDs))
        let records = saved.tabs.filter { toOpenIDs.contains($0.id) }
        guard target.tabs.count + records.filter({ live[$0.id] == nil }).count <= 256 else { throw .limit }
        let additional: Int
        if restore {
            let allSavedViews = Set(live.values.map(\.id))
            let destinationRootIDs = Set(toOpen.map(\.tabIdentity))
            additional = originalRoots.filter { destinationRootIDs.contains($0.tabIdentity) }
                .flatMap(\.tabIDs).filter { !allSavedViews.contains($0) }.count
        } else {
            additional = 0
        }
        let changed = SavedWorkspace(id: saved.id, name: saved.name, tabs: records, selected: saved.selected,
                                     splitLayouts: toOpen.filter { $0.tabIDs.count > 1 }, focusByTab: saved.focusByTab)
        let restoredViews = target.apply(changed, machines: machines, regroup: restore, preserveSelection: !restore,
                                        reusing: live, reservedViewIDs: otherViewIDs,
                                        freshSplitIDs: toOpen.contains { otherRoots.contains($0.tabIdentity) })
        let aliases = live.compactMapValues { $0.id }.filter { $0.key != $0.value }
        let resultingRoots = target.rootLayouts
        let affected = Set(restoredViews.values)
        let opened = resultingRoots.filter { root in
            !affected.isDisjoint(with: root.tabIDs) && (restore || !original.contains(root.tabIdentity))
        }.map(\.tabIdentity)
        return SavedLayoutChange(opened: opened, preserved: preserved, aliases: aliases, additionalViews: additional)
    }
}
