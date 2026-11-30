import AppKit
import Testing
@testable import RUWAC

@MainActor
struct FileTransferPickerTests {
    private let directory = RemoteDirectory(path: "/generated", parent: "/", entries: [], truncated: false)

    @Test func configuresNativePanelsForEachDirection() throws {
        let sftp = try #require(try FileTransferPicker.upload(.sftp, directory).makePanel() as? NSOpenPanel)
        #expect(sftp.canChooseFiles && !sftp.canChooseDirectories && !sftp.allowsMultipleSelection)
        let rsync = try #require(try FileTransferPicker.upload(.rsync, directory).makePanel() as? NSOpenPanel)
        #expect(rsync.canChooseFiles && rsync.canChooseDirectories && !rsync.allowsMultipleSelection)

        let folder = RemoteFile(name: "Tree 漢字", directory: true, link: false, size: nil)
        let target = try #require(try FileTransferPicker.download(.rsync, directory, folder).makePanel() as? NSOpenPanel)
        #expect(!target.canChooseFiles && target.canChooseDirectories && !target.allowsMultipleSelection)
        let document = RemoteFile(name: "Report 漢字.txt", directory: false, link: false, size: 8)
        let save = try FileTransferPicker.download(.sftp, directory, document).makePanel()
        #expect(!(save is NSOpenPanel))
        #expect(save.nameFieldStringValue == document.name)

        let local = URL(filePath: "/private/tmp/rw-transfer-fixture", directoryHint: .isDirectory)
        let downloaded = try FileTransferPicker.download(.rsync, directory, folder).copy(for: local)
        #expect(!downloaded.upload && !downloaded.overwrite)
        #expect(downloaded.local.path == local.appending(path: folder.name).path)
        #expect(downloaded.remote == "/generated/Tree 漢字")
        let renamed = local.appending(path: "Selected name.txt")
        let renamedCopy = try FileTransferPicker.download(.sftp, directory, document).copy(for: renamed)
        #expect(renamedCopy.local == renamed && renamedCopy.remote == "/generated/Report 漢字.txt")
        let uploaded = try FileTransferPicker.upload(.sftp, directory).copy(for: renamed)
        #expect(uploaded.upload && uploaded.remote == "/generated/Selected name.txt")

        let invalid = local.appending(path: "invalid\nname")
        #expect(throws: DesktopError.self) {
            try FileTransferPicker.upload(.sftp, directory).copy(for: invalid)
        }
    }

    @Test func reportsAnUnavailableSystemOpenPanel() {
        #expect(throws: DesktopError.self) { try NativeFilePanel.open { nil } }
    }

    @Test func cancelsTheOwningWindowsNativeSaveSheet() async throws {
        let item = RemoteFile(name: "Generated.txt", directory: false, link: false, size: 1)
        try await cancelsSheet(for: .download(.sftp, directory, item), displaysOpenPanel: false)
    }

    @Test func cancelsTheOwningWindowsNativeOpenSheet() async throws {
        try await cancelsSheet(for: .upload(.sftp, directory), displaysOpenPanel: true)
    }

    private func cancelsSheet(for picker: FileTransferPicker, displaysOpenPanel: Bool) async throws {
        let root = URL(filePath: "/private/tmp").appending(path: "rw-picker-" + UUID().uuidString)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: false,
                                                attributes: [.posixPermissions: 0o700])
        defer { try? FileManager.default.removeItem(at: root) }
        let owner = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 640, height: 420),
                             styleMask: [.titled], backing: .buffered, defer: false)
        owner.isReleasedWhenClosed = false
        owner.makeKeyAndOrderFront(nil)
        defer { owner.close() }
        let panel = try picker.makePanel()
        #expect((panel is NSOpenPanel) == displaysOpenPanel)
        panel.directoryURL = root
        defer { if owner.attachedSheet === panel { panel.cancel(nil) } }

        var choseDestination = false
        picker.present(panel, in: { owner }) { _ in choseDestination = true }
        try await wait { owner.attachedSheet === panel }
        panel.cancel(nil)
        try await wait { owner.attachedSheet == nil }
        #expect(!choseDestination)
        #expect(try FileManager.default.contentsOfDirectory(atPath: root.path).isEmpty)
    }

    @Test(.enabled(if: ProcessInfo.processInfo.environment["RUWAC_WINDOW_FIXTURE_PLIST"] != nil))
    func revealsOnlyVerifiedLocalDownloads() async throws {
        let env = ProcessInfo.processInfo.environment
        let preferencesPath = try #require(env["RUWAC_WINDOW_FIXTURE_PLIST"])
        let state = try #require(env["XDG_STATE_HOME"])
        // A fixture failure must never fall back to the user's transfer journal.
        let fixturePath = URL(filePath: preferencesPath).deletingLastPathComponent().deletingLastPathComponent()
        #expect(URL(filePath: state).deletingLastPathComponent().path == fixturePath.path)
        guard URL(filePath: state).deletingLastPathComponent().path == fixturePath.path else { return }

        let preferences = try PropertyListDecoder().decode([String: Data].self, from: Data(contentsOf: URL(filePath: preferencesPath)))
        let data = try #require(preferences[MachineLibraryStore.libraryKey])
        let machine = try #require(JSONDecoder().decode([Machine].self, from: data).first)
        let transfers = FileTransfers()
        let files = try await FileTransfers.listDirectory("~", on: machine)
        let scratch = fixturePath.appending(path: "finder-test-" + UUID().uuidString)
        try FileManager.default.createDirectory(at: scratch, withIntermediateDirectories: false,
                                                attributes: [.posixPermissions: 0o700])
        defer { try? FileManager.default.removeItem(at: scratch) }
        let target = scratch.appending(path: "Selected 漢字.txt")
        let source = files.appending("window-move-marker.txt")
        let download = FileTransferCopy(method: .sftp, local: target, remote: source, upload: false)

        var selected: [URL] = []
        transfers.revealCompletedDownload { selected += $0 }
        #expect(selected.isEmpty)
        transfers.start(.copy(download), on: machine)
        #expect(transfers.completedDownload == nil)
        try await wait { !transfers.busy }
        #expect(transfers.issue == nil)
        #expect(try String(contentsOf: target, encoding: .utf8) == "generated SFTP fixture")
        transfers.revealCompletedDownload { selected += $0 }
        #expect(selected.map { $0.resolvingSymlinksInPath().path } == [target.resolvingSymlinksInPath().path])

        let moved = scratch.appending(path: "existing file")
        try FileManager.default.moveItem(at: target, to: moved)
        try FileManager.default.createSymbolicLink(at: target, withDestinationURL: moved)
        transfers.revealCompletedDownload { selected += $0 }
        #expect(selected.count == 1 && transfers.completedDownload == nil && transfers.issue != nil)

        let upload = FileTransferCopy(method: .sftp, local: moved,
                                      remote: files.appending("uploaded-" + UUID().uuidString), upload: true)
        transfers.start(.copy(upload), on: machine)
        try await wait { !transfers.busy }
        #expect(transfers.issue == nil && transfers.completedDownload == nil)
    }

    private func wait(_ condition: () -> Bool) async throws {
        let limit = ContinuousClock.now + .seconds(15)
        while !condition() {
            guard ContinuousClock.now < limit else { throw DesktopError.timeout }
            try await Task.sleep(for: .milliseconds(20))
        }
    }
}
