import AppKit
import SwiftUI

struct RDPCanvas: NSViewRepresentable {
    let image: CGImage?
    let display: RDPPreferences.Display
    let selected: Bool
    let send: ([String: Any], Bool) -> Void
    let focus: (Bool) -> Void
    let resize: (Int, Int, Int) -> Void
    var selectionPaste: ((NSWindow, @escaping () -> Bool, @escaping (Bool) -> Void) -> Bool)?

    var focusRequest = 0

    func makeNSView(context: Context) -> RDPImageView {
        let view = RDPImageView(frame: .zero)
        view.clipsToBounds = true
        return view
    }

    func updateNSView(_ view: RDPImageView, context: Context) {
        view.send = send
        view.focusChanged = focus
        view.resize = resize
        view.selectionPaste = selectionPaste
        view.display = display
        view.update(image: image, selected: selected)
        view.applyFocusRequest(focusRequest)
    }

    static func dismantleNSView(_ view: RDPImageView, coordinator: ()) {
        view.deactivate()
    }
}

final class RDPImageView: NSView {
    private struct ScanCode {
        let scan: UInt8
        var extended = false
    }

    private static let standardKeys: [UInt16: UInt8] = [
        0: 0x1e, 1: 0x1f, 2: 0x20, 3: 0x21, 4: 0x23, 5: 0x22, 6: 0x2c, 7: 0x2d,
        8: 0x2e, 9: 0x2f, 11: 0x30, 12: 0x10, 13: 0x11, 14: 0x12, 15: 0x13, 16: 0x15,
        17: 0x14, 18: 0x02, 19: 0x03, 20: 0x04, 21: 0x05, 22: 0x07, 23: 0x06, 24: 0x0d,
        25: 0x0a, 26: 0x08, 27: 0x0c, 28: 0x09, 29: 0x0b, 30: 0x1b, 31: 0x18, 32: 0x16,
        33: 0x1a, 34: 0x17, 35: 0x19, 36: 0x1c, 37: 0x26, 38: 0x24, 39: 0x28, 40: 0x25,
        41: 0x27, 42: 0x2b, 43: 0x33, 44: 0x35, 45: 0x31, 46: 0x32, 47: 0x34, 48: 0x0f,
        49: 0x39, 50: 0x29, 51: 0x0e, 53: 0x01, 56: 0x2a, 57: 0x3a, 58: 0x38, 59: 0x1d,
        60: 0x36, 65: 0x53, 67: 0x37, 69: 0x4e, 75: 0x35, 78: 0x4a, 82: 0x52, 83: 0x4f,
        84: 0x50, 85: 0x51, 86: 0x4b, 87: 0x4c, 88: 0x4d, 89: 0x47, 91: 0x48, 92: 0x49,
        96: 0x3f, 97: 0x40, 98: 0x41, 99: 0x3d, 100: 0x42, 101: 0x43, 103: 0x57, 109: 0x44,
        111: 0x58, 118: 0x3e, 120: 0x3c, 122: 0x3b,
    ]
    private static let extendedKeys: [UInt16: UInt8] = [
        54: 0x5c, 55: 0x5b, 61: 0x38, 62: 0x1d, 75: 0x35, 76: 0x1c, 114: 0x52, 115: 0x47,
        116: 0x49, 117: 0x53, 119: 0x4f, 121: 0x51, 123: 0x4b, 124: 0x4d, 125: 0x50, 126: 0x48,
    ]
    private static let modifiers: [UInt16: NSEvent.ModifierFlags] = [
        54: .command, 55: .command, 56: .shift, 57: .capsLock, 58: .option,
        59: .control, 60: .shift, 61: .option, 62: .control,
    ]

    private var image: CGImage?
    private var selected = false
    private var focused = false
    private var pressed: [UInt16: ScanCode] = [:]
    private var leftOptionPending = false
    private var pointerButtons: Set<String> = []
    private var lastPointer: (x: Int, y: Int)?
    private var tracking: NSTrackingArea?
    private var resizeRequest: DispatchWorkItem?
    private struct Viewport: Equatable {
        let size: RDPViewportSize
        let scale: Int
    }

    private var lastViewport: Viewport?
    private var focusRequest = 0
    private var pendingMiddle: UUID?
    private var interceptedMiddle = false
    private var middleRelease: CGPoint?
    private let isWindowActive: (NSWindow) -> Bool

    var display: RDPPreferences.Display = .dynamic
    var send: (([String: Any], Bool) -> Void)?
    var focusChanged: ((Bool) -> Void)?
    var resize: ((Int, Int, Int) -> Void)?
    var selectionPaste: ((NSWindow, @escaping () -> Bool, @escaping (Bool) -> Void) -> Bool)?

    var hasSelectionFocus: Bool {
        focused && focusContextIsActive
    }

    private var focusContextIsActive: Bool {
        guard selected, image != nil, let window else { return false }
        return isWindowActive(window) && window.firstResponder === self
    }

    override convenience init(frame frameRect: NSRect) {
        self.init(frame: frameRect, isWindowActive: Self.activeWindow)
    }

    init(frame frameRect: NSRect, isWindowActive: @escaping (NSWindow) -> Bool) {
        self.isWindowActive = isWindowActive
        super.init(frame: frameRect)
    }

    required init?(coder: NSCoder) {
        isWindowActive = Self.activeWindow
        super.init(coder: coder)
    }

    private static func activeWindow(_ window: NSWindow) -> Bool {
        NSApp.isActive && window.isKeyWindow
    }

    override var acceptsFirstResponder: Bool { true }

    override func isAccessibilityElement() -> Bool { image != nil }
    override func accessibilityRole() -> NSAccessibility.Role? { .image }
    override func accessibilityLabel() -> String? { "Remote desktop" }
    override func accessibilityHelp() -> String? { "Displays the remote screen as an image." }

    override func becomeFirstResponder() -> Bool {
        let accepted = super.becomeFirstResponder()
        if accepted { DispatchQueue.main.async { [weak self] in self?.refreshFocus() } }
        return accepted
    }

    override func resignFirstResponder() -> Bool {
        deactivate()
        return super.resignFirstResponder()
    }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        updateViewport()
        NotificationCenter.default.removeObserver(self)
        guard let window else { deactivate(); return }
        NotificationCenter.default.addObserver(self, selector: #selector(windowActivated), name: NSWindow.didBecomeKeyNotification, object: window)
        NotificationCenter.default.addObserver(self, selector: #selector(windowDeactivated), name: NSWindow.didResignKeyNotification, object: window)
        if selected && image != nil { window.makeFirstResponder(self) }
    }

    @objc private func windowActivated() { refreshFocus() }
    @objc private func windowDeactivated() { deactivate() }

    func update(image: CGImage?, selected: Bool) {
        let newlySelected = selected && !self.selected
        let firstFrame = image != nil && self.image == nil
        let lostFrame = image == nil && self.image != nil
        self.selected = selected
        self.image = image
        needsDisplay = true
        if firstFrame || lostFrame {
            NSAccessibility.post(element: superview ?? self, notification: .layoutChanged)
        }
        if selected && (newlySelected || firstFrame) && image != nil {
            DispatchQueue.main.async { [weak self] in
                guard let self, self.selected, self.image != nil else { return }
                self.window?.makeFirstResponder(self)
                self.refreshFocus()
            }
        }
        if !selected || image == nil { deactivate() }
        updateViewport()
    }

    func deactivate() {
        pendingMiddle = nil
        guard focused else { return }
        focused = false
        let keys = pressed.values.map { ["scan": Int($0.scan), "extended": $0.extended] as [String: Any] }
        if !keys.isEmpty { send?(["kind": "release_keys", "keys": keys], false) }
        if let lastPointer {
            for button in pointerButtons {
                send?(["kind": "release_pointer", "x": lastPointer.x, "y": lastPointer.y, "action": "\(button)_up"], false)
            }
        }
        pressed.removeAll()
        leftOptionPending = false
        pointerButtons.removeAll()
        focusChanged?(false)
    }

    func applyFocusRequest(_ request: Int) {
        guard request != focusRequest else { return }
        focusRequest = request
        DispatchQueue.main.async { [weak self] in
            guard let self, self.selected else { return }
            self.window?.makeFirstResponder(self)
            self.refreshFocus()
        }
    }

    private func refreshFocus() {
        guard focusContextIsActive else { return }
        if !focused { focused = true; focusChanged?(true) }
    }

    override func layout() {
        super.layout()
        updateViewport()
    }

    override func viewDidChangeBackingProperties() {
        super.viewDidChangeBackingProperties()
        updateViewport()
    }

    private func updateViewport() {
        guard display == .dynamic, selected, image != nil, let window, let size = RDPViewportSize(bounds.size) else {
            resizeRequest?.cancel()
            resizeRequest = nil
            lastViewport = nil
            return
        }
        let viewport = Viewport(size: size, scale: min(500, max(100, Int(window.backingScaleFactor * 100))))
        guard viewport != lastViewport else { return }
        lastViewport = viewport
        resizeRequest?.cancel()
        let update = DispatchWorkItem { [weak self] in
            self?.resize?(viewport.size.width, viewport.size.height, viewport.scale)
        }
        resizeRequest = update
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.3, execute: update)
    }

    override func updateTrackingAreas() {
        if let tracking { removeTrackingArea(tracking) }
        let newArea = NSTrackingArea(rect: .zero, options: [.mouseMoved, .activeInKeyWindow, .inVisibleRect], owner: self)
        addTrackingArea(newArea)
        tracking = newArea
        super.updateTrackingAreas()
    }

    override func draw(_ dirtyRect: NSRect) {
        NSColor.black.setFill()
        dirtyRect.fill()
        guard let image else { return }
        let rect = imageRect(image)
        let drawing = NSImage(cgImage: image, size: NSSize(width: image.width, height: image.height))
        drawing.draw(in: rect, from: .zero, operation: .sourceOver, fraction: 1)
    }

    func imageRect(_ image: CGImage) -> NSRect {
        if display == .stretch { return bounds }
        let size = NSSize(width: image.width, height: image.height)
        let ratio = display == .native ? 1 : min(bounds.width / size.width, bounds.height / size.height)
        let width = size.width * ratio
        let height = size.height * ratio
        return NSRect(x: (bounds.width - width) / 2, y: (bounds.height - height) / 2, width: width, height: height)
    }

    override func mouseMoved(with event: NSEvent) { pointer(event, action: "move") }
    override func mouseDragged(with event: NSEvent) { pointer(event, action: "move") }
    override func rightMouseDragged(with event: NSEvent) { pointer(event, action: "move") }
    override func otherMouseDragged(with event: NSEvent) { pointer(event, action: "move") }
    override func mouseDown(with event: NSEvent) { click(event, button: "left", down: true) }
    override func mouseUp(with event: NSEvent) { click(event, button: "left", down: false) }
    override func rightMouseDown(with event: NSEvent) { click(event, button: "right", down: true) }
    override func rightMouseUp(with event: NSEvent) { click(event, button: "right", down: false) }
    override func otherMouseDown(with event: NSEvent) {
        guard event.buttonNumber == 2 else { return }
        window?.makeFirstResponder(self)
        refreshFocus()
        pendingMiddle = nil
        interceptedMiddle = false
        middleRelease = nil
        if focused, let window, let image, let down = position(event), let selectionPaste {
            let id = UUID()
            let geometry = imageRect(image)
            let dimensions = CGSize(width: image.width, height: image.height)
            pendingMiddle = id
            let current: () -> Bool = { [weak self, weak window] in
                guard let self, let window, let image = self.image else { return false }
                return self.pendingMiddle == id && self.window === window && self.hasSelectionFocus
                    && CGSize(width: image.width, height: image.height) == dimensions && self.imageRect(image) == geometry
            }
            interceptedMiddle = selectionPaste(window, current) { [weak self] confirmed in
                guard let self, current() else { return }
                self.pendingMiddle = nil
                if confirmed {
                    self.emitPointer("middle_down", at: down)
                    if let up = self.middleRelease { self.emitPointer("middle_up", at: up) }
                    else { self.pointerButtons.insert("middle") }
                }
            }
            if interceptedMiddle { return }
            pendingMiddle = nil
        }
        click(event, button: "middle", down: true)
    }

    override func otherMouseUp(with event: NSEvent) {
        guard event.buttonNumber == 2 else { return }
        if interceptedMiddle {
            if pendingMiddle != nil {
                guard let position = position(event) else { pendingMiddle = nil; return }
                middleRelease = position
            } else if pointerButtons.contains("middle") {
                click(event, button: "middle", down: false)
            }
            return
        }
        click(event, button: "middle", down: false)
    }

    override func scrollWheel(with event: NSEvent) {
        pendingMiddle = nil
        let vertical = Int(event.scrollingDeltaY * (event.hasPreciseScrollingDeltas ? 3 : 30))
        let horizontal = Int(event.scrollingDeltaX * (event.hasPreciseScrollingDeltas ? 3 : 30))
        if vertical != 0 { pointer(event, action: "wheel", amount: vertical) }
        if horizontal != 0 { pointer(event, action: "horizontal_wheel", amount: horizontal) }
    }

    private func click(_ event: NSEvent, button: String, down: Bool) {
        if down && button != "middle" { pendingMiddle = nil }
        if down { window?.makeFirstResponder(self); refreshFocus() }
        guard focused else { return }
        if down { pointerButtons.insert(button) } else { pointerButtons.remove(button) }
        pointer(event, action: "\(button)_\(down ? "down" : "up")")
    }

    private func pointer(_ event: NSEvent, action: String, amount: Int? = nil) {
        guard focused, let point = position(event) else { return }
        emitPointer(action, at: point, amount: amount)
    }

    private func position(_ event: NSEvent) -> CGPoint? {
        guard let image else { return nil }
        let rect = imageRect(image)
        guard rect.width > 0, rect.height > 0 else { return nil }
        let point = convert(event.locationInWindow, from: nil)
        let x = max(0, min(image.width - 1, Int((point.x - rect.minX) / rect.width * CGFloat(image.width))))
        let y = max(0, min(image.height - 1, Int((rect.maxY - point.y) / rect.height * CGFloat(image.height))))
        return CGPoint(x: x, y: y)
    }

    private func emitPointer(_ action: String, at point: CGPoint, amount: Int? = nil) {
        lastPointer = (Int(point.x), Int(point.y))
        var input: [String: Any] = ["kind": "pointer", "action": action, "x": Int(point.x), "y": Int(point.y)]
        if let amount { input["amount"] = max(-256, min(255, amount)) }
        send?(input, action == "move")
    }

    override func keyDown(with event: NSEvent) {
        pendingMiddle = nil
        if leftOptionPending {
            leftOptionPending = false
            keyboard(58, down: true)
        }
        keyboard(event.keyCode, down: true)
    }
    override func keyUp(with event: NSEvent) {
        if pressed[event.keyCode] != nil { keyboard(event.keyCode, down: false) }
    }

    override func flagsChanged(with event: NSEvent) {
        guard let modifier = Self.modifiers[event.keyCode] else { return }
        if event.keyCode == 58 {
            if event.modifierFlags.rawValue & WorkspaceShortcutView.leftOptionMask != 0 {
                leftOptionPending = true
            } else {
                leftOptionPending = false
                if pressed[58] != nil { keyboard(58, down: false) }
            }
        } else if event.keyCode == 61 {
            let down = event.modifierFlags.rawValue & WorkspaceShortcutView.rightOptionMask != 0
            if down != (pressed[61] != nil) { keyboard(61, down: down) }
        } else if modifier == .capsLock {
            keyboard(event.keyCode, down: true)
            keyboard(event.keyCode, down: false)
        } else {
            keyboard(event.keyCode, down: event.modifierFlags.contains(modifier) && pressed[event.keyCode] == nil)
        }
    }

    private func keyboard(_ key: UInt16, down: Bool) {
        guard focused else { return }
        let scan = Self.extendedKeys[key].map { ScanCode(scan: $0, extended: true) } ??
            Self.standardKeys[key].map { ScanCode(scan: $0) }
        guard let scan else { return }
        if down { pressed[key] = scan } else { pressed.removeValue(forKey: key) }
        send?(["kind": "key", "scan": Int(scan.scan), "extended": scan.extended, "down": down], false)
    }
}
