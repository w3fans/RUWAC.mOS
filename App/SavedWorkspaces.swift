import Foundation
import SwiftUI

struct SavedWorkspace: Codable, Identifiable, Equatable {
    enum OpenError: LocalizedError, Equatable {
        case empty, limit, conflict, incompleteTab

        var code: String {
            switch self {
            case .empty: "WORKSPACE_EMPTY"
            case .limit: "LIMIT"
            case .conflict, .incompleteTab: "WORKSPACE_CONFLICT"
            }
        }

        var errorDescription: String? {
            switch self {
            case .empty: "The saved workspace has no views."
            case .limit: "This workspace exceeds its view limit."
            case .conflict: "The saved workspace contains conflicting view or tab identities."
            case .incompleteTab: "Part of this saved tab is already open. Choose Restore Layout to rebuild it."
            }
        }
    }

    var roots: [WorkspaceLayout] {
        var emitted: Set<UUID> = []
        return tabs.compactMap { view in
            let root = splitLayouts?.first { $0.tabIDs.contains(view.id) } ?? .tab(view.id)
            return emitted.insert(root.tabIdentity).inserted ? root : nil
        }
    }

    struct Tab: Codable, Hashable, Identifiable {
        enum Kind: String, Codable { case machine, desktop, files, localSession, sshTerminal, missing }
        let id: UUID
        let kind: Kind
        let title: String
        let machine: UUID?
        let session: String?
        let engineEndpoint: String?
        let directory: String?
        let terminalRecipe: TerminalRecipe?

        init(kind: Kind, title: String, machine: UUID? = nil, session: String? = nil,
             engineEndpoint: String? = nil, directory: String? = nil, terminalRecipe: TerminalRecipe? = nil,
             id: UUID = UUID()) {
            self.id = id
            self.kind = kind
            self.title = title
            self.machine = machine
            self.session = session
            self.engineEndpoint = engineEndpoint
            self.directory = directory
            self.terminalRecipe = terminalRecipe
        }
    }

    let id: UUID
    let name: String
    let tabs: [Tab]
    let selected: UUID?
    let splitLayouts: [WorkspaceLayout]?
    let focusByTab: [UUID: UUID]?

    init(id: UUID = UUID(), name: String, tabs: [Tab], selected: UUID?, splitLayouts: [WorkspaceLayout]? = nil,
         focusByTab: [UUID: UUID]? = nil) {
        self.id = id
        self.name = name
        self.tabs = tabs
        self.selected = selected
        self.splitLayouts = splitLayouts
        self.focusByTab = focusByTab
    }

    func validateForOpening() throws(OpenError) {
        guard !tabs.isEmpty else { throw .empty }
        guard tabs.count <= 64 else { throw .limit }
        let ids = Set(tabs.map(\.id))
        let layouts = splitLayouts ?? []
        let members = layouts.flatMap(\.tabIDs)
        let roots = Set(layouts.map(\.tabIdentity))
        guard ids.count == tabs.count, Set(members).count == members.count, Set(members).isSubset(of: ids),
              roots.count == layouts.count, roots.isDisjoint(with: ids) else { throw .conflict }
    }
}

enum SavedWorkspaceAction { case open, restore, newWindow }

struct SavedWorkspacePicker: View {
    @Environment(\.dismiss) private var dismiss
    @State private var selection: SavedWorkspace.ID?
    let workspaces: [SavedWorkspace]
    let open: (SavedWorkspace, SavedWorkspaceAction) -> Void

    private func choose(_ action: SavedWorkspaceAction) {
        guard let workspace = workspaces.first(where: { $0.id == selection }) else { return }
        dismiss()
        open(workspace, action)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("Saved Workspaces").font(.title2.bold())
            if workspaces.isEmpty {
                ContentUnavailableView("No Saved Workspaces", systemImage: "rectangle.stack")
            } else {
                List(workspaces, selection: $selection) { workspace in
                    LabeledContent(workspace.name, value: "\(workspace.tabs.count) tabs").tag(workspace.id)
                }
            }
            HStack {
                Spacer()
                Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction)
                HStack {
                    Button("Open in New Window") { choose(.newWindow) }
                    Button("Restore Layout") { choose(.restore) }
                    Button("Open") { choose(.open) }.keyboardShortcut(.defaultAction)
                }.disabled(selection == nil)
            }
        }
        .padding(20)
        .frame(width: 510, height: 310)
        .onAppear { selection = workspaces.first?.id }
    }
}
