import AppKit
import SwiftUI
import SwiftTerm
import UniformTypeIdentifiers

/// A selection owned by RUWAC, independent of the system pasteboards.
@MainActor @Observable
final class WorkspaceSelection: NSObject {
    static let maximumBytes = 128 * 1024

    var allowOffers = false {
        didSet { if !allowOffers { discardOffer() } }
    }

    private enum Content { case local(String), offered(String), remote(String, UUID) }
    private(set) var revision: UInt64 = 0
    @ObservationIgnored private var content: Content?
    @ObservationIgnored private weak var offeredWindow: NSWindow?
    private let foreground: @MainActor () -> NSWindow?

    init(foreground: @escaping @MainActor () -> NSWindow? = {
        guard NSApp?.isActive == true, let window = NSApp.keyWindow,
              window.isKeyWindow, window.isVisible else { return nil }
        return window
    }) {
        self.foreground = foreground
        super.init()
        let notifications = NotificationCenter.default
        notifications.addObserver(self, selector: #selector(windowLostFocus(_:)), name: NSWindow.didResignKeyNotification, object: nil)
        notifications.addObserver(self, selector: #selector(windowLostFocus(_:)), name: NSWindow.willCloseNotification, object: nil)
        notifications.addObserver(self, selector: #selector(applicationLostFocus(_:)), name: NSApplication.didResignActiveNotification, object: nil)
    }

    func remember(_ text: String) {
        offeredWindow = nil
        content = Self.valid(text) ? .local(text) : nil
        revision &+= 1
    }

    func offer(_ text: String, within windows: [NSWindow]) throws(WorkspaceAPI.Failure) {
        guard allowOffers else {
            throw WorkspaceAPI.Failure("PRIMARY_REFUSED", "Selection reception is disabled")
        }
        guard let window = foreground(), windows.contains(where: { $0 === window }) else {
            throw WorkspaceAPI.Failure("PRIMARY_REFUSED", "Focus the receiving RUWAC window")
        }
        guard Self.valid(text) else {
            throw WorkspaceAPI.Failure("PRIMARY_REFUSED", "Selection is empty, oversized or contains NUL")
        }
        offeredWindow = window
        content = .offered(text)
        revision &+= 1
    }

    func text(in window: NSWindow) -> String? {
        guard foreground() === window else { return nil }
        switch content {
        case .local(let text): return text
        case .offered(let text) where window === offeredWindow && allowOffers: return text
        case .remote(let text, _): return text
        default: return nil
        }
    }

    func rememberRemote(_ text: String, from origin: UUID, initial: Bool) {
        guard !initial || outboundRevision(excluding: origin) == 0,
              !text.isEmpty, text.utf8.count <= 1024 * 1024, !text.utf8.contains(0) else { return }
        offeredWindow = nil
        content = .remote(text, origin)
        revision &+= 1
    }

    func outboundRevision(excluding origin: UUID) -> UInt64 {
        if case .remote(_, let source) = content, source == origin { return 0 }
        return content == nil ? 0 : revision
    }

    func selection(in window: NSWindow, for origin: UUID) -> (text: String, revision: UInt64)? {
        let revision = outboundRevision(excluding: origin)
        guard revision != 0, let text = text(in: window) else { return nil }
        return (text, revision)
    }

    private static func valid(_ text: String) -> Bool {
        !text.isEmpty && text.utf8.count <= maximumBytes && !text.utf8.contains(0)
    }

    @objc private func windowLostFocus(_ notification: Notification) {
        if (notification.object as? NSWindow) === offeredWindow { discardOffer() }
    }

    @objc private func applicationLostFocus(_ notification: Notification) { discardOffer() }

    private func discardOffer() {
        if case .offered = content {
            content = nil
            offeredWindow = nil
            revision &+= 1
        }
    }
}

private struct WorkspaceSelectionKey: EnvironmentKey {
    static let defaultValue: WorkspaceSelection? = nil
}

extension EnvironmentValues {
    var workspaceSelection: WorkspaceSelection? {
        get { self[WorkspaceSelectionKey.self] }
        set { self[WorkspaceSelectionKey.self] = newValue }
    }
}

private struct TerminalScreenText {
    let text: NSString
    let lines: [NSRange]

    init(rows: [String]) {
        let visible = rows.lastIndex(where: { !$0.isEmpty }).map { rows[...$0] } ?? rows.prefix(0)
        var offset = 0
        self.lines = visible.enumerated().map { index, line in
            let count = line.utf16.count + (index + 1 < visible.count ? 1 : 0)
            defer { offset += count }
            return NSRange(location: offset, length: count)
        }
        self.text = visible.joined(separator: "\n") as NSString
    }

    func contains(_ range: NSRange) -> Bool {
        range.location >= 0 && range.location <= text.length && range.length >= 0
            && range.length <= text.length - range.location
    }

    func line(at index: Int) -> Int {
        guard index >= 0, index <= text.length else { return NSNotFound }
        return lines.firstIndex { NSLocationInRange(index, $0) }
            ?? (index == text.length ? lines.indices.last : nil) ?? NSNotFound
    }
}

final class WorkspaceTerminalView: LocalProcessTerminalView {
    weak var workspaceSelection: WorkspaceSelection?
    weak var sizingControl: TerminalSizingControl?
    var displayPalette = TerminalAppearance.Palette.standard
    var displayPaletteVivid = true
    lazy var defaultTerminalColors = (background: nativeBackgroundColor, foreground: nativeForegroundColor, caret: caretColor)
    private(set) var engineTextSelectionReady = false

    override func isAccessibilityElement() -> Bool { true }
    override func accessibilityRole() -> NSAccessibility.Role? { .textArea }
    override func accessibilityLabel() -> String? { "Terminal output" }
    override func accessibilityHelp() -> String? { "Read the visible terminal text. Use the keyboard to type in the terminal." }
    override func isAccessibilitySelectorAllowed(_ selector: Selector) -> Bool {
        selector != #selector(setAccessibilityValue(_:)) && super.isAccessibilitySelectorAllowed(selector)
    }

    override func accessibilityValue() -> Any? { accessibleTerminal.text as String }
    override func accessibilityNumberOfCharacters() -> Int { accessibleTerminal.text.length }
    override func accessibilityVisibleCharacterRange() -> NSRange {
        NSRange(location: 0, length: accessibleTerminal.text.length)
    }

    override func accessibilityString(for range: NSRange) -> String? {
        let screen = accessibleTerminal
        guard screen.contains(range) else { return nil }
        return screen.text.substring(with: range)
    }

    override func accessibilityLine(for index: Int) -> Int { accessibleTerminal.line(at: index) }

    override func accessibilityRange(forLine line: Int) -> NSRange {
        let screen = accessibleTerminal
        return screen.lines.indices.contains(line) ? screen.lines[line] : NSRange(location: NSNotFound, length: 0)
    }

    override func accessibilityFrame(for range: NSRange) -> NSRect {
        let screen = accessibleTerminal
        let terminal = getTerminal()
        guard screen.contains(range), let window, let pixels = cellSizeInPixels(source: terminal) else { return .zero }
        let start = screen.line(at: range.location)
        let end = screen.line(at: range.location + max(0, range.length - 1))
        guard start != NSNotFound, end != NSNotFound, pixels.height > 0 else { return .zero }
        let height = CGFloat(pixels.height) / window.backingScaleFactor
        let y = isFlipped ? bounds.minY + CGFloat(start) * height : bounds.maxY - CGFloat(end + 1) * height
        let rows = NSRect(x: bounds.minX, y: y, width: bounds.width, height: CGFloat(end - start + 1) * height)
        return window.convertToScreen(convert(rows.intersection(bounds), to: nil))
    }

    private var accessibleTerminal: TerminalScreenText {
        let terminal = getTerminal()
        let rows = (0..<terminal.rows).map { row in
            terminal.getLine(row: row)?.translateToString(trimRight: true, skipNullCellsFollowingWide: true) {
                terminal.getCharacter(for: $0)
            }.replacingOccurrences(of: "\u{0}", with: " ") ?? ""
        }
        return TerminalScreenText(rows: rows)
    }

    func enableDesktopControls(copy: Bool) {
        getTerminal().registerOscHandler(code: 7779) { [weak self] message in
            guard let self else { return }
            if copy && message.elementsEqual("text-ready".utf8) {
                self.engineTextSelectionReady = true
            } else if message.elementsEqual("sizing-ready".utf8) {
                self.sizingControl?.markReady(self)
            }
        }
    }

    var onProcessExit: (() -> Void)?

    override func processTerminated(_ source: LocalProcess, exitCode: Int32?) {
        super.processTerminated(source, exitCode: exitCode)
        sizingControl?.detach(self)
        engineTextSelectionReady = false
        onProcessExit?()
    }
    var draftDestination: DraftDestination? {
        didSet { if oldValue != draftDestination { cancelAttachment(); cancelLink() } }
    }
    var fileLinksAllowed = false
    var linkOpener: (URL) -> Void = { NSWorkspace.shared.open($0) }
    var linkEngine: () throws -> LocalEngine = { try LocalEngine.open() }
    private var linkTask: Task<Void, Never>?
    private var consumingLinkPress = false
    private var pressedLink: LinkHit?

    private struct LinkHit: Equatable {
        let text: String
        let row: Int
        let column: Int
    }

    private var attachment: Task<Void, Never>?
    private var attachmentID = UUID()

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        cancelAttachment()
        cancelLink()
        let notifications = NotificationCenter.default
        notifications.removeObserver(self, name: NSWindow.didResignKeyNotification, object: nil)
        if let window {
            notifications.addObserver(self, selector: #selector(windowResignedKey(_:)), name: NSWindow.didResignKeyNotification, object: window)
        }
    }

    @objc private func windowResignedKey(_ notification: Notification) { cancelAttachment(); cancelLink() }

    override func mouseDown(with event: NSEvent) {
        cancelLink()
        consumingLinkPress = false
        pressedLink = nil
        let modifiers = event.modifierFlags.intersection([.command, .control, .option, .shift])
        if event.buttonNumber == 0, event.clickCount == 1, modifiers == .control || modifiers == .command,
           let hit = linkHit(for: event) {
            consumingLinkPress = true
            pressedLink = hit
            return
        }
        super.mouseDown(with: event)
    }

    override func mouseDragged(with event: NSEvent) {
        if consumingLinkPress {
            pressedLink = nil
            return
        }
        super.mouseDragged(with: event)
    }

    override func mouseUp(with event: NSEvent) {
        if consumingLinkPress {
            defer { consumingLinkPress = false; pressedLink = nil }
            if let pressedLink, linkHit(for: event) == pressedLink {
                openVisibleLink(pressedLink.text, hit: pressedLink)
            }
            return
        }
        super.mouseUp(with: event)
        if !reportsMouse(event) { rememberSelection() }
    }

    private func linkHit(for event: NSEvent) -> LinkHit? {
        let terminal = getTerminal()
        guard let pixels = cellSizeInPixels(source: terminal), pixels.width > 0, pixels.height > 0 else { return nil }
        let point = convert(event.locationInWindow, from: nil)
        guard bounds.contains(point) else { return nil }
        let scale = window?.backingScaleFactor ?? 1
        let column = Int(point.x * scale / CGFloat(pixels.width))
        let row = Int((bounds.height - point.y) * scale / CGFloat(pixels.height))
        guard let text = visibleLink(row: row, column: column) else { return nil }
        return LinkHit(text: text, row: row, column: column)
    }

    private func visibleLink(row: Int, column: Int) -> String? {
        let terminal = getTerminal()
        guard (0..<terminal.rows).contains(row), (0..<terminal.cols).contains(column) else { return nil }
        if let link = terminal.link(at: .screen(Position(col: column, row: row)), mode: .explicitAndImplicit) {
            return link
        }
        guard let line = terminal.getLine(row: row) else { return nil }
        var cells: [Character] = []
        var hitIndex = 0
        var continuation = false
        for index in 0..<terminal.cols {
            let cell = line[index]
            if index == column { hitIndex = continuation ? max(0, cells.count - 1) : cells.count }
            if continuation {
                continuation = false
                continue
            }
            let character = terminal.getCharacter(for: cell)
            cells.append(character == "\0" ? " " : character)
            continuation = cell.width == 2
        }
        guard let token = TerminalLinks.visibleWord(in: cells, at: hitIndex) else { return nil }
        return token.hasPrefix("/") || token.lowercased().hasPrefix("file:") ? token : nil
    }

    func openVisibleLink(_ raw: String) { openVisibleLink(raw, hit: nil) }

    private func openVisibleLink(_ raw: String, hit: LinkHit?) {
        cancelLink()
        if let url = TerminalLinks.webURL(raw) {
            linkOpener(url)
            return
        }
        guard raw.hasPrefix("/") || raw.lowercased().hasPrefix("file:"),
              fileLinksAllowed, let destination = draftDestination, destination.machine.isLocal,
              let window, let engine = try? linkEngine() else { return }
        linkTask = Task { [weak self, weak window] in
            guard await TerminalLinks.verifyLocalPane(destination, engine: engine),
                  !Task.isCancelled, let self, let window, self.window === window,
                  self.fileLinksAllowed, self.draftDestination == destination,
                  hit.map({ self.visibleLink(row: $0.row, column: $0.column) == raw }) ?? true,
                  let url = TerminalLinks.fileURL(raw) else { return }
            self.linkOpener(url)
        }
    }

    func cancelLink() {
        linkTask?.cancel()
        linkTask = nil
    }

    override func otherMouseDown(with event: NSEvent) {
        if event.buttonNumber == 2, !reportsMouse(event), canPasteSelection {
            pasteSelection(nil)
        } else {
            super.otherMouseDown(with: event)
        }
    }

    override func copy(_ sender: Any) {
        rememberSelection()
        super.copy(sender)
    }

    override func paste(_ sender: Any) {
        let board = NSPasteboard.general
        if draftDestination != nil, board.string(forType: .string) == nil, let source = clipboardImage() {
            attach(source)
        } else {
            super.paste(sender)
        }
    }

    override func menu(for event: NSEvent) -> NSMenu? {
        guard !reportsMouse(event) else { return super.menu(for: event) }
        let menu = NSMenu()
        for (title, action) in [("Copy", #selector(copy(_:))), ("Paste", #selector(paste(_:))),
                                ("Paste Selection", #selector(pasteSelection(_:))),
                                ("Select Text…", #selector(selectTerminalText(_:)))] {
            let item = menu.addItem(withTitle: title, action: action, keyEquivalent: "")
            item.target = self
        }
        if draftDestination != nil {
            menu.addItem(.separator())
            menu.addItem(withTitle: "Attach PNG…", action: #selector(choosePNG(_:)), keyEquivalent: "").target = self
            menu.addItem(withTitle: "Attach Clipboard Image", action: #selector(attachClipboardImage(_:)), keyEquivalent: "").target = self
        }
        if window != nil {
            addSSHShortcuts(to: menu, from: MachineLibraryStore().effectiveMachines())
        }
        return menu
    }

    func addSSHShortcuts(to menu: NSMenu, from machines: [Machine]) {
        let shortcuts = SSHHostShortcuts(machines)
        menu.addItem(.separator())
        menu.addItem(withTitle: "Add Terminal Machine…", action: #selector(addSSHHost(_:)), keyEquivalent: "").target = self
        for (title, machines) in [("Recent SSH Connections", shortcuts.recent), ("Saved SSH Hosts", shortcuts.saved)]
            where !machines.isEmpty {
            let list = NSMenu(title: title)
            for machine in machines {
                let item = list.addItem(withTitle: machine.name, action: #selector(openSSHHost(_:)), keyEquivalent: "")
                item.target = self
                item.representedObject = machine
                item.toolTip = machine.host
            }
            let parent = NSMenuItem(title: title, action: nil, keyEquivalent: "")
            menu.addItem(parent)
            parent.submenu = list
        }
    }

    @objc private func addSSHHost(_ sender: NSMenuItem) { postSSHShortcut(.add) }

    @objc private func openSSHHost(_ sender: NSMenuItem) {
        if let machine = sender.representedObject as? Machine { postSSHShortcut(.connect(machine)) }
    }

    private func postSSHShortcut(_ request: SSHHostShortcuts.Request) {
        guard let window, window.attachedSheet == nil else { return }
        NotificationCenter.default.post(name: SSHHostShortcuts.requested, object: window, userInfo: ["request": request])
    }

    override func validateUserInterfaceItem(_ item: NSValidatedUserInterfaceItem) -> Bool {
        if item.action == #selector(openSSHHost(_:)) || item.action == #selector(addSSHHost(_:)) {
            return window != nil && window?.attachedSheet == nil
        }
        if item.action == #selector(pasteSelection(_:)) { return canPasteSelection }
        if item.action == #selector(selectTerminalText(_:)) { return window?.attachedSheet == nil && window != nil }
        if item.action == #selector(choosePNG(_:)) { return draftDestination != nil && process.running && attachment == nil }
        if item.action == #selector(attachClipboardImage(_:)) {
            return draftDestination != nil && process.running && attachment == nil
                && NSPasteboard.general.availableType(from: [.png, .tiff]) != nil
        }
        return super.validateUserInterfaceItem(item)
    }

    @objc func selectTerminalText(_ sender: Any?) {
        guard let window, window.attachedSheet == nil else { return }
        if engineTextSelectionReady, process.running {
            guard window.makeFirstResponder(self) else { return }
            send(data: Array("\u{1b}]7779;select-text\u{7}".utf8)[...])
            return
        }
        // SwiftTerm exports NUL placeholders for the trailing cells of wide characters.
        let text = String(decoding: getTerminal().getBufferAsData().filter { $0 != 0 }, as: UTF8.self)
        let scroll = NSTextView.scrollableTextView()
        scroll.frame.size = NSSize(width: 580, height: 260)
        guard let selection = scroll.documentView as? NSTextView else { return }
        selection.isEditable = false
        let paragraph = NSMutableParagraphStyle()
        paragraph.lineHeightMultiple = lineSpacing
        var style: [NSAttributedString.Key: Any] = [.font: font, .paragraphStyle: paragraph]
        if displayPalette != .standard {
            selection.backgroundColor = nativeBackgroundColor
            style[.foregroundColor] = nativeForegroundColor
        }
        selection.textStorage?.setAttributedString(NSAttributedString(string: text, attributes: style))
        selection.setAccessibilityLabel("Terminal output")

        let alert = NSAlert()
        alert.messageText = "Select Terminal Text"
        alert.accessoryView = scroll
        alert.addButton(withTitle: "Use as Selection")
        alert.addButton(withTitle: "Close").keyEquivalent = "\u{1b}"
        alert.beginSheetModal(for: window) { [weak self, weak window] result in
            guard let self, let window, self.window === window, result == .alertFirstButtonReturn,
                  let range = Range(selection.selectedRange(), in: selection.string), !range.isEmpty else { return }
            self.workspaceSelection?.remember(String(selection.string[range]))
        }
        alert.window.makeFirstResponder(selection)
        selection.scrollRangeToVisible(NSRange(location: text.utf16.count, length: 0))
    }

    @objc private func choosePNG(_ sender: Any?) {
        guard let window, let destination = draftDestination, attachment == nil, window.attachedSheet == nil else { return }
        let panel: NSOpenPanel
        do {
            panel = try NativeFilePanel.open()
        } catch {
            guard self.window === window, draftDestination == destination, window.attachedSheet == nil else { return }
            showDraftImageNotice(error.localizedDescription, in: window)
            return
        }
        guard self.window === window, draftDestination == destination, attachment == nil, window.attachedSheet == nil else { return }
        panel.allowedContentTypes = [.png]
        panel.allowsMultipleSelection = false
        panel.canChooseDirectories = false
        panel.beginSheetModal(for: window) { [weak self, weak window] reply in
            guard reply == .OK, let url = panel.url else { return }
            DispatchQueue.main.async {
                guard let self, let window, self.window === window, self.draftDestination == destination else { return }
                self.attach(.file(url))
            }
        }
    }

    @objc private func attachClipboardImage(_ sender: Any?) {
        if let source = clipboardImage() { attach(source) }
    }

    private func clipboardImage() -> DraftImageSource? {
        let board = NSPasteboard.general
        guard let type = board.availableType(from: [.png, .tiff]), let data = board.data(forType: type) else { return nil }
        return .clipboard(data)
    }

    private func attach(_ source: DraftImageSource) {
        guard attachment == nil, process.running, let window, let destination = draftDestination,
              window.isKeyWindow, NSApp.isActive, window.makeFirstResponder(self) else { return }
        let id = UUID()
        attachmentID = id
        attachment = Task { [weak self, weak window] in
            let current: @MainActor @Sendable () -> Bool = { [weak self, weak window] in
                guard let self, let window else { return false }
                return self.attachmentID == id && self.draftDestination == destination && self.window === window
                    && self.process.running && NSApp.isActive && window.isKeyWindow && window.firstResponder === self
            }
            let monitor = Task { [weak self] in
                while !Task.isCancelled {
                    guard current() else { self?.cancelAttachment(); return }
                    do { try await Task.sleep(for: .milliseconds(50)) }
                    catch { return }
                }
            }
            defer {
                monitor.cancel()
                if self?.attachmentID == id { self?.attachment = nil }
            }
            let message: String
            do {
                let result = try await DraftImageAttachment(engine: LocalEngine.open())
                    .attach(source, to: destination, whileCurrent: current)
                message = result.observed ? "An image appeared in the draft. Review it before submitting."
                    : "RUWAC queued the image. Check the draft before trying again."
            } catch is CancellationError { return }
            catch { message = error.localizedDescription + " Check the draft before trying again." }
            guard current(), let window else { return }
            self?.showDraftImageNotice(message, in: window)
        }
    }

    private func showDraftImageNotice(_ message: String, in window: NSWindow) {
        let alert = NSAlert()
        alert.messageText = "Draft Image"
        alert.informativeText = message
        alert.beginSheetModal(for: window, completionHandler: nil)
    }

    func cancelAttachment() {
        attachment?.cancel()
        attachment = nil
        attachmentID = UUID()
    }

    private func reportsMouse(_ event: NSEvent) -> Bool {
        let terminal = getTerminal()
        let bypass = event.modifierFlags.contains(.shift) && !terminal.mouseShiftCapture
        return allowMouseReporting && terminal.mouseMode != .off && !bypass
    }

    private func rememberSelection() {
        if selection.active { workspaceSelection?.remember(selection.getSelectedText()) }
    }

    private var canPasteSelection: Bool { process.running && selectionTextForPaste() != nil }

    private func selectionTextForPaste() -> String? {
        // Preserve tabs and line breaks while refusing terminal escape sequences.
        guard let window, let text = workspaceSelection?.text(in: window),
              text.unicodeScalars.allSatisfy({ scalar in
                  switch scalar.value {
                  case 9, 10, 13: true
                  case 0...31, 127...159: false
                  default: true
                  }
              }) else { return nil }
        return text
    }

    @objc func pasteSelection(_ sender: Any?) {
        guard process.running, let text = selectionTextForPaste(), window?.makeFirstResponder(self) == true else { return }
        if getTerminal().bracketedPasteMode {
            send(txt: "\u{1B}[200~" + text + "\u{1B}[201~")
        } else {
            send(txt: text)
        }
    }
}
