import AppKit
import CoreFoundation
import CryptoKit
import Foundation
import OSLog

@MainActor
final class WorkspaceAPI {
    private static let logger = Logger(subsystem: "com.pzb.ruwac.mac", category: "workspace")
    private static let methods = [
        "workspace.describe", "workspace.list", "workspace.activate", "workspace.focus",
        "workspace.saved", "workspace.save", "workspace.open", "workspace.restore", "workspace.openWindow",
        "workspace.events.subscribe", "workspace.events.poll", "workspace.events.unsubscribe",
        "host.list", "host.query",
        "clipboard.primary.offer",
        "rdp.list", "rdp.query", "rdp.open", "rdp.reconnect", "rdp.disconnect",
    ]

    private let windows: WorkspaceWindows
    private let workspaceID: String
    private let instanceID = WorkspaceAPI.id("gui", UUID())
    private lazy var events = WorkspaceEvents(instance: instanceID) { [weak self] in self?.eventSnapshot() }
    private let machines: @MainActor () -> [Machine]
    private var lifecycleReplies: [Data: LifecycleReply] = [:]
    private static let lifecycleMethods = ["workspace.save", "workspace.open", "workspace.restore", "workspace.openWindow"]

    private struct LifecycleReply {
        let method: String
        let params: Data
        let result: Result<[String: Any], Failure>
    }

    init(windows: WorkspaceWindows, socket: String, machines: @escaping @MainActor () -> [Machine]) {
        self.windows = windows
        let hash = SHA256.hash(data: Data(socket.utf8)).prefix(16).map { String(format: "%02x", $0) }.joined()
        workspaceID = "workspace_" + hash
        self.machines = machines
    }

    func handle(_ data: Data, until deadline: ContinuousClock.Instant) -> Data? {
        guard let request = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let id = request["id"] as? String, !id.isEmpty, id.utf8.count <= 128 else { return nil }
        let method = request["method"] as? String ?? ""
        let action = Self.methods.contains(method) ? method : "unsupported"
        let payload: [String: Any]
        let verdict: String
        do {
            guard request.keys.allSatisfy(["version", "id", "method", "params", "idempotency_key"].contains),
                  let version = Self.integer(request["version"]),
                  let params = request["params"] as? [String: Any] else {
                throw Failure("INVALID_REQUEST", "Invalid workspace request")
            }
            guard version == 0 else { throw Failure("UNSUPPORTED_VERSION", "GUI protocol requires version 0") }
            let isLifecycle = Self.lifecycleMethods.contains(method)
            let key: String?
            if let value = request["idempotency_key"], !(value is NSNull) {
                guard isLifecycle, let text = value as? String, !text.isEmpty,
                      Machine.singleLine(text, limit: 128) else {
                    throw Failure("INVALID_REQUEST", "Invalid workspace idempotency key")
                }
                key = text
            } else {
                key = nil
            }
            try Self.check(deadline)
            let result = isLifecycle
                ? try lifecycle(method, params: params, key: key, deadline: deadline)
                : try exchange(method, params: params, deadline: deadline)
            payload = ["result": result]
            verdict = "allowed"
        } catch let failure as Failure {
            payload = ["error": ["code": failure.code, "message": failure.message]]
            verdict = failure.code
        } catch let failure as SavedWorkspace.OpenError {
            payload = ["error": ["code": failure.code, "message": failure.localizedDescription]]
            verdict = failure.code
        } catch {
            payload = ["error": ["code": "INVALID_PROFILE", "message": "The configured workspace request could not be applied"]]
            verdict = "INVALID_PROFILE"
        }
        Self.logger.info("workspace IPC \(action, privacy: .public) \(verdict, privacy: .public)")
        let envelope = payload.merging(["version": 0, "id": id]) { original, _ in original }
        if let result = try? JSONSerialization.data(withJSONObject: envelope), result.count <= WorkspaceSocket.frameLimit {
            return result
        }
        return try? JSONSerialization.data(withJSONObject: [
            "version": 0, "id": id,
            "error": ["code": "LIMIT", "message": "Workspace response exceeds the frame limit"],
        ])
    }

    private func exchange(_ method: String, params: [String: Any], deadline: ContinuousClock.Instant) throws -> [String: Any] {
        switch method {
        case "workspace.describe":
            try empty(params)
            return [
                "protocol": 0, "gui_api": 4,
                "gui_version": Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "",
                "workspace_id": workspaceID, "gui_instance": instanceID, "methods": Self.methods,
                "permissions": ["metadata_read": true, "focus_control": windows.allowAutomationFocus,
                                "workspace_lifecycle_control": windows.allowAutomationFocus, "rdp_lifecycle_control": windows.allowAutomationRDP,
                                "clipboard_read": false, "primary_write": windows.selection.allowOffers, "remote_input": false],
                "transport": ["same_uid": true, "frame_limit": WorkspaceSocket.frameLimit,
                              "peer_limit": WorkspaceSocket.peerLimit, "queue_limit": WorkspaceSocket.peerLimit,
                              "max_rdp_views": 64],
            ]
        case "workspace.list":
            try empty(params)
            return inventory()
        case "clipboard.primary.offer":
            guard params.count == 1, let text = params["text"] as? String else {
                throw Failure("INVALID_REQUEST", "Expected one bounded text selection")
            }
            try Self.check(deadline)
            try windows.selection.offer(text, within: windows.inventories.compactMap(\.window))
            return ["offered": true]
        case "workspace.events.subscribe", "workspace.events.poll", "workspace.events.unsubscribe":
            return try events.exchange(method, params)
        case "host.list", "host.query":
            return try WorkspaceHostInventory.exchange(method, params, machines: machines())
        case "workspace.saved":
            try empty(params)
            return ["saved_workspaces": try savedCatalog().map(summary)]
        case "workspace.activate", "workspace.focus":
            let isTab = method == "workspace.activate"
            let id = try target(params, kind: isTab ? "tab" : "view")
            guard windows.allowAutomationFocus else { throw Failure.denied }
            for window in windows.inventories {
                for root in window.rootLayouts {
                    let focused: UUID
                    if isTab && root.tabIdentity == id {
                        focused = window.rememberedFocus(in: root)
                    } else if !isTab && root.tabIDs.contains(id) {
                        focused = id
                    } else { continue }
                    window.selected = focused
                    windows.show(window)
                    return ["selected_tab": Self.id("tab", root.tabIdentity), "focused_view": Self.id("view", focused)]
                }
            }
            throw Failure.stale
        case "rdp.list":
            try empty(params)
            return ["views": desktopViews.map { metadata($0.0, in: $0.1) }]
        case "rdp.query", "rdp.reconnect", "rdp.disconnect":
            let id = try target(params, kind: "view")
            if method != "rdp.query" && !windows.allowAutomationRDP { throw Failure.denied }
            guard let (tab, owner) = desktopViews.first(where: { $0.0.id == id }),
                  let worker = tab.state.desktop else { throw Failure.stale }
            if method == "rdp.disconnect" { worker.close() }
            if method == "rdp.reconnect", case .remoteDesktop(let machine, _) = tab.content {
                try reconnect(worker, machine: machine, deadline: deadline)
            }
            return metadata(tab, in: owner)
        case "rdp.open":
            guard params.keys.allSatisfy(["profile", "activate"].contains),
                  let id = Self.parse(params["profile"], kind: "endpoint"),
                  params["activate"] == nil || Self.boolean(params["activate"]) != nil else {
                throw Failure("INVALID_TARGET", "An existing RDP endpoint ID is required")
            }
            let activate = Self.boolean(params["activate"]) ?? false
            guard windows.allowAutomationRDP, !activate || windows.allowAutomationFocus else { throw Failure.denied }
            guard desktopViews.count < 64 else { throw Failure("LIMIT", "RDP automation view limit reached") }
            guard let owner = activeInventory ?? windows.inventories.first else { throw Failure.stale }
            guard let machine = machines().first(where: { $0.id == id && $0.profile.connection.usesRDP }) else {
                throw Failure("PROFILE_UNAVAILABLE", "The saved RDP endpoint is unavailable")
            }
            let tab = WorkspaceTab(title: machine.name, icon: "display", content: .remoteDesktop(machine, autoConnect: false))
            guard let worker = tab.state.desktop else { throw Failure.stale }
            try reconnect(worker, machine: machine, deadline: deadline)
            owner.adopt(tab)
            if activate || owner.selected == nil { owner.selected = tab.id }
            if activate { windows.show(owner) }
            return metadata(tab, in: owner)
        default:
            throw Failure("UNSUPPORTED_METHOD", "Workspace method unavailable")
        }
    }

    private func lifecycle(_ method: String, params: [String: Any], key: String?,
                           deadline: ContinuousClock.Instant) throws -> [String: Any] {
        let operation: () throws -> [String: Any]
        if method == "workspace.save" {
            guard params.count == 1, let name = params["name"] as? String, !name.isEmpty,
                  Machine.singleLine(name, limit: 128) else {
                throw Failure("INVALID_REQUEST", "A bounded snapshot name is required")
            }
            operation = { try self.saveWorkspace(named: name, deadline: deadline) }
        } else {
            let id = try target(params, kind: "workspace")
            operation = { try self.openWorkspace(id, method: method, deadline: deadline) }
        }
        guard windows.allowAutomationFocus else { throw Failure.denied }
        guard let key else { return try operation() }
        let cacheKey = Data(key.utf8)
        let signature = try JSONSerialization.data(withJSONObject: params, options: .sortedKeys)
        if let cached = lifecycleReplies[cacheKey] {
            guard cached.method == method, cached.params == signature else {
                throw Failure("IDEMPOTENCY_CONFLICT", "Key belongs to another workspace request")
            }
            return try cached.result.get()
        }
        guard lifecycleReplies.count < 128 else { throw Failure("LIMIT", "GUI-instance idempotency cache full") }
        let result: Result<[String: Any], Failure>
        do {
            result = .success(try operation())
        } catch let failure as Failure {
            result = .failure(failure)
        } catch let failure as SavedWorkspace.OpenError {
            result = .failure(Failure(failure.code, failure.localizedDescription))
        } catch {
            result = .failure(Failure("WORKSPACE_UNAVAILABLE", "Saved workspace unavailable or rejected"))
        }
        lifecycleReplies[cacheKey] = LifecycleReply(method: method, params: signature, result: result)
        return try result.get()
    }

    private func saveWorkspace(named name: String, deadline: ContinuousClock.Instant) throws -> [String: Any] {
        guard let checkpoint = (activeInventory ?? windows.inventories.first)?.checkpoint else {
            throw Failure("WORKSPACE_EMPTY", "There are no workspace views to save")
        }
        var catalog = try savedCatalog()
        guard catalog.count < 64 else { throw Failure("LIMIT", "Saved workspace catalog is full") }
        let entry = SavedWorkspace(name: name, tabs: checkpoint.tabs, selected: checkpoint.selected,
                                   splitLayouts: checkpoint.splitLayouts, focusByTab: checkpoint.focusByTab)
        catalog.append(entry)
        let bytes = try JSONEncoder().encode(catalog)
        guard bytes.count <= WorkspaceSocket.frameLimit else { throw Failure("LIMIT", "Saved workspace catalog is full") }
        try Self.check(deadline)
        windows.preferences.set(bytes, forKey: "mac-saved-workspaces-v1")
        return summary(entry)
    }

    private func openWorkspace(_ id: UUID, method: String, deadline: ContinuousClock.Instant) throws -> [String: Any] {
        guard let entry = try savedCatalog().first(where: { $0.id == id }) else { throw Failure.stale }
        if method == "workspace.openWindow" {
            let configuredMachines = machines()
            try Self.check(deadline)
            let owner = try windows.openSavedInNewWindow(entry, machines: configuredMachines)
            return ["window": true, "tabs": owner.rootLayouts.count, "name": entry.name]
        }
        guard let owner = activeInventory ?? windows.inventories.first else { throw Failure.stale }
        let restore = method == "workspace.restore"
        let configuredMachines = machines()
        try Self.check(deadline)
        let change = try windows.applySaved(entry, to: owner, machines: configuredMachines, restore: restore)
        let aliases = Dictionary(uniqueKeysWithValues: change.aliases.map { (Self.id("view", $0.key), Self.id("view", $0.value)) })
        return ["workspace_id": Self.id("workspace", id),
                "opened_tabs": change.opened.map { Self.id("tab", $0) },
                "already_open_tabs": change.preserved.map { Self.id("tab", $0) }, "restored": restore,
                "view_identity_aliases": aliases, "additional_views_preserved": change.additionalViews,
                "remote_connections_started": false, "terminal_processes_started": false]
    }

    private func savedCatalog() throws -> [SavedWorkspace] {
        guard let data = windows.preferences.data(forKey: "mac-saved-workspaces-v1"), !data.isEmpty else { return [] }
        guard data.count <= WorkspaceSocket.frameLimit,
              let entries = try? JSONDecoder().decode([SavedWorkspace].self, from: data) else {
            throw Failure("WORKSPACE_UNAVAILABLE", "Saved workspace catalog could not be read")
        }
        return entries
    }

    private func summary(_ entry: SavedWorkspace) -> [String: Any] {
        ["id": Self.id("workspace", entry.id), "name": entry.name, "tabs": entry.tabs.count,
         "terminal_sessions": Set(entry.tabs.compactMap(\.session)).count]
    }

    private var activeInventory: WorkspaceInventory? {
        guard NSApp.isActive else { return nil }
        return windows.inventories.first(where: { $0.window?.isKeyWindow == true })
    }

    private var desktopViews: [(WorkspaceTab, WorkspaceInventory)] {
        windows.inventories.flatMap { window in
            window.tabs.filter { $0.state.desktop != nil }.map { ($0, window) }
        }
    }

    private func inventory() -> [String: Any] {
        let active = activeInventory
        let windows = windows.inventories
        let fallback = active ?? windows.first
        let rows = windows.map(windowRow)
        var result = fallback.map(windowRow) ?? [:]
        let focused = inputFocus(in: active)
        result["input_focus_view"] = focused.map { Self.id("view", $0.id) } as Any? ?? NSNull()
        result["window_active"] = active != nil
        result["workspace_id"] = workspaceID
        result["gui_instance"] = instanceID
        result["windows"] = rows
        result["tabs"] = rows.flatMap { $0["tabs"] as? [[String: Any]] ?? [] }
        result["views"] = windows.flatMap { window in
            window.rootLayouts.flatMap { group in
                group.tabIDs.compactMap { id -> [String: Any]? in
                    guard let tab = window.tabs.first(where: { $0.id == id }) else { return nil }
                    return ["id": Self.id("view", id), "tab": Self.id("tab", group.tabIdentity),
                            "kind": kind(tab), "session": tab.state.session as Any? ?? NSNull()]
                }
            }
        }
        return result
    }

    private func inputFocus(in window: WorkspaceInventory?) -> WorkspaceTab? {
        guard let window, let input = window.window?.firstResponder as? NSView else { return nil }
        return window.tabs.first {
            guard $0.id == window.selected, let host = $0.mountedHost, host.window === window.window else { return false }
            return input === host || input.isDescendant(of: host)
        }
    }

    private func eventSnapshot() -> WorkspaceEvents.Snapshot {
        let active = activeInventory
        let selected = (active ?? windows.inventories.first)
        let root = selected?.rootLayouts.first { layout in selected?.selected.map(layout.tabIDs.contains) ?? false }
        let tabs = windows.inventories.flatMap { window in
            window.rootLayouts.map { (Self.id("tab", $0.tabIdentity), WorkspaceEvents.Layout(shape: $0, owner: window.id)) }
        }
        let remotes = desktopViews.compactMap { tab, _ -> (String, WorkspaceEvents.RDP)? in
            guard let worker = tab.state.desktop else { return nil }
            return (Self.id("view", tab.id), .init(phase: worker.phase == "ready" ? "disconnected" : worker.phase,
                                                  frameAvailable: worker.frame != nil))
        }
        return .init(tabs: Dictionary(tabs, uniquingKeysWith: { first, _ in first }),
                     focus: inputFocus(in: active).map { Self.id("view", $0.id) },
                     selected: root.map { Self.id("tab", $0.tabIdentity) }, active: active != nil,
                     desktops: Dictionary(remotes, uniquingKeysWith: { first, _ in first }))
    }

    private func windowRow(_ window: WorkspaceInventory) -> [String: Any] {
        let focused = window.selected
        let roots = window.rootLayouts
        let selected = roots.first { root in focused.map(root.tabIDs.contains) ?? false }
        return ["id": Self.id("window", window.id),
                "focused_view": focused.map { Self.id("view", $0) } as Any? ?? NSNull(),
                "selected_tab": selected.map { Self.id("tab", $0.tabIdentity) } as Any? ?? NSNull(),
                "tabs": roots.map { root in
                    ["id": Self.id("tab", root.tabIdentity),
                     "title": window.tabs.first(where: { $0.id == root.firstTab })?.title ?? "",
                     "layout": layout(root, in: window)]
                }]
    }

    private func layout(_ root: WorkspaceLayout, in window: WorkspaceInventory) -> [String: Any] {
        switch root {
        case .tab(let id):
            let tab = window.tabs.first(where: { $0.id == id })
            return ["id": Self.id("view", id), "kind": tab.map(kind) ?? "ended",
                    "mapped": tab?.mountedHost?.window != nil]
        case .split(_, let axis, let fraction, let first, let second):
            return ["split": axis == .sideBySide ? "horizontal" : "vertical", "ratio": fraction,
                    "first": layout(first, in: window), "second": layout(second, in: window)]
        }
    }

    private func kind(_ tab: WorkspaceTab) -> String {
        switch tab.content {
        case .remoteDesktop: "rdp"
        case .machine: "workspace"
        case .files: "files"
        case .terminal, .daemonTerminal, .sshTerminal: "terminal"
        case .missing: "ended"
        }
    }

    private func metadata(_ tab: WorkspaceTab, in owner: WorkspaceInventory) -> [String: Any] {
        let root = owner.rootLayouts.first { $0.tabIDs.contains(tab.id) }
        let worker = tab.state.desktop
        var result: [String: Any] = [
            "id": Self.id("view", tab.id),
            "tab": root.map { Self.id("tab", $0.tabIdentity) } as Any? ?? NSNull(),
            "phase": worker?.phase == "ready" ? "disconnected" : worker?.phase as Any? ?? NSNull(),
            "decoded_updates": worker?.decodedUpdates ?? 0,
        ]
        if case .remoteDesktop(let machine, _) = tab.content {
            result["profile"] = Self.id("endpoint", machine.id)
            result["display_mode"] = machine.profile.rdp.display.rawValue
        }
        if let frame = worker?.frame { result["size"] = [frame.width, frame.height] }
        return result
    }

    private func reconnect(_ worker: RDPWorker, machine: Machine, deadline: ContinuousClock.Instant) throws {
        let settings = machine.profile.rdp
        guard let password = try RDPKeychain.servicePassword(for: machine, settings: settings) else {
            throw Failure("INVALID_PROFILE", "The saved endpoint needs an RDP password in Keychain")
        }
        try Self.check(deadline)
        guard windows.allowAutomationRDP else { throw Failure.denied }
        try worker.start(settings: settings, password: password)
    }

    private func empty(_ params: [String: Any]) throws {
        guard params.isEmpty else { throw Failure("INVALID_REQUEST", "This operation takes an empty parameter object") }
    }

    private func target(_ params: [String: Any], kind: String) throws -> UUID {
        guard params.count == 1, let id = Self.parse(params["id"], kind: kind) else {
            throw Failure("INVALID_TARGET", "An explicit \(kind) ID is required")
        }
        return id
    }

    static func parse(_ value: Any?, kind: String) -> UUID? {
        guard let text = value as? String, text.hasPrefix(kind + "_") else { return nil }
        let digits = Array(text.dropFirst(kind.count + 1))
        guard digits.count == 32, digits.allSatisfy({ $0.isASCII && $0.isHexDigit }) else { return nil }
        let cuts = [0, 8, 12, 16, 20, 32]
        return UUID(uuidString: zip(cuts, cuts.dropFirst()).map { String(digits[$0..<$1]) }.joined(separator: "-"))
    }

    static func id(_ kind: String, _ value: UUID) -> String {
        kind + "_" + value.uuidString.replacingOccurrences(of: "-", with: "").lowercased()
    }

    private static func check(_ deadline: ContinuousClock.Instant) throws {
        guard ContinuousClock.now < deadline else { throw Failure("GUI_TIMEOUT", "Expired workspace request was not applied") }
    }

    static func integer(_ value: Any?) -> Int? {
        guard let number = value as? NSNumber, CFGetTypeID(number) != CFBooleanGetTypeID(),
              !["f", "d"].contains(String(cString: number.objCType)) else { return nil }
        return Int(number.stringValue)
    }

    static func boolean(_ value: Any?) -> Bool? {
        guard let number = value as? NSNumber, CFGetTypeID(number) == CFBooleanGetTypeID() else { return nil }
        return number.boolValue
    }

    struct Failure: Error {
        let code: String
        let message: String

        init(_ code: String, _ message: String) {
            self.code = code
            self.message = message
        }

        static let denied = Failure("PERMISSION_DENIED", "Enable this automation permission in the Workspace menu")
        static let stale = Failure("STALE_TARGET", "The workspace target is unavailable or closed")
    }
}
