import AppKit
import Testing
@testable import RUWAC

@MainActor
struct RDPCanvasTests {
    @Test func exposesOnlyTheConnectedFrameInTheNativeAccessibilityTree() throws {
        let canvas = RDPImageView(frame: .zero)
        #expect(!canvas.isAccessibilityElement())
        canvas.update(image: try frame(), selected: true)
        #expect(canvas.isAccessibilityElement())
        #expect(canvas.accessibilityRole() == .image)
        #expect(canvas.accessibilityLabel() == "Remote desktop")
        #expect(canvas.accessibilityHelp() == "Displays the remote screen as an image.")
        canvas.update(image: nil, selected: true)
        #expect(!canvas.isAccessibilityElement())
    }

    @Test func fitsTheEntireRemoteImageInsideANarrowWorkspace() throws {
        let canvas = RDPImageView(frame: NSRect(x: 0, y: 0, width: 320, height: 300))
        let image = try frame()
        canvas.display = .native
        #expect(canvas.imageRect(image).width == 640)
        canvas.display = .fit
        #expect(canvas.imageRect(image) == NSRect(x: 0, y: 30, width: 320, height: 240))
        #expect(RDPPreferences().display == .fit)

        let encoded = try JSONEncoder().encode(RDPPreferences(display: .dynamic))
        #expect(try JSONDecoder().decode(RDPPreferences.self, from: encoded).display == .dynamic)
    }

    @Test func renegotiatesScalingAtTheSameNativeViewportSize() async throws {
        let bounds = NSRect(x: 0, y: 0, width: 641, height: 480)
        let window = FixtureWindow(contentRect: bounds, styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        defer { window.close() }
        let canvas = RDPImageView(frame: bounds, isWindowActive: { _ in false })
        window.contentView = canvas
        var dispatched: [Viewport] = []
        canvas.resize = { dispatched.append(Viewport(width: $0, height: $1, scale: $2)) }
        let image = try frame()
        canvas.update(image: image, selected: true)
        let first = try await firstViewport { dispatched.first }
        #expect(first == Viewport(width: 640, height: 480, scale: Int(window.backingScaleFactor * 100)))

        let nextScale: CGFloat = window.backingScaleFactor == 1 ? 2 : 1
        window.fixtureBackingScale = nextScale
        canvas.viewDidChangeBackingProperties()
        let second = try await firstViewport { dispatched.dropFirst().first }
        #expect(second == Viewport(width: first.width, height: first.height, scale: Int(nextScale * 100)))
        #expect(second.scale != first.scale)

        window.fixtureBackingScale = CGFloat(first.scale) / 100
        canvas.viewDidChangeBackingProperties()
        let third = try await firstViewport { dispatched.dropFirst(2).first }
        #expect(third == first)
        #expect(dispatched.count == 3)
    }

    private struct Viewport: Equatable {
        let width: Int
        let height: Int
        let scale: Int
    }

    private final class FixtureWindow: NSWindow {
        var fixtureBackingScale: CGFloat?
        override var backingScaleFactor: CGFloat { fixtureBackingScale ?? super.backingScaleFactor }
    }

    private func firstViewport(_ read: () -> Viewport?) async throws -> Viewport {
        let deadline = ContinuousClock.now + .seconds(3)
        while ContinuousClock.now < deadline {
            if let value = read() { return value }
            try await Task.sleep(for: .milliseconds(20))
        }
        return try #require(read())
    }

    private func frame() throws -> CGImage {
        let context = try #require(CGContext(data: nil, width: 640, height: 480, bitsPerComponent: 8,
                                            bytesPerRow: 0, space: CGColorSpaceCreateDeviceRGB(),
                                            bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue))
        return try #require(context.makeImage())
    }
}
