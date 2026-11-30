import AppKit

@MainActor
enum NativeFilePanel {
    static func open(using factory: () -> NSOpenPanel? = RUWACCreateOpenPanel) throws -> NSOpenPanel {
        // AppKit can return nil when its out-of-process file picker is unavailable.
        guard let panel = factory() else {
            throw DesktopError.failed("macOS could not open a file picker. Try again.")
        }
        return panel
    }
}

@MainActor
enum FileTransferPicker {
    case upload(FileTransferCopy.Method, RemoteDirectory)
    case download(FileTransferCopy.Method, RemoteDirectory, RemoteFile)

    func makePanel() throws -> NSSavePanel {
        switch self {
        case .upload(let method, _):
            let panel = try NativeFilePanel.open()
            panel.canChooseFiles = true
            panel.canChooseDirectories = method == .rsync
            panel.allowsMultipleSelection = false
            panel.prompt = "Choose Source"
            return panel
        case .download(.rsync, _, let entry) where entry.directory:
            let panel = try NativeFilePanel.open()
            panel.canChooseFiles = false
            panel.canChooseDirectories = true
            panel.allowsMultipleSelection = false
            panel.prompt = "Choose Destination"
            return panel
        case .download(_, _, let entry):
            let panel = NSSavePanel()
            panel.nameFieldStringValue = entry.name
            return panel
        }
    }

    func present(_ panel: NSSavePanel, in currentWindow: @escaping () -> NSWindow?,
                 onSelection: @escaping (Result<FileTransferCopy, Error>) -> Void) {
        guard let owner = currentWindow(), owner.attachedSheet == nil else { return }
        panel.beginSheetModal(for: owner) { response in
            guard response == .OK, let selection = panel.url else { return }
            Task { @MainActor in
                guard currentWindow() === owner else { return }
                onSelection(Result { try copy(for: selection) })
            }
        }
    }

    func copy(for selection: URL) throws -> FileTransferCopy {
        guard selection.isFileURL, selection.path.hasPrefix("/") else { throw DesktopError.invalidReply }
        switch self {
        case .upload(let method, let directory):
            guard Self.validName(selection.lastPathComponent) else {
                throw DesktopError.failed("Choose a file or folder with a single-line name.")
            }
            return FileTransferCopy(method: method, local: selection,
                                    remote: directory.appending(selection.lastPathComponent), upload: true)
        case .download(let method, let directory, let entry):
            guard Self.validName(entry.name) else { throw DesktopError.invalidReply }
            let target = method == .rsync && entry.directory ? selection.appending(path: entry.name) : selection
            return FileTransferCopy(method: method, local: target, remote: directory.appending(entry.name), upload: false)
        }
    }

    static func validName(_ name: String) -> Bool {
        !name.isEmpty && name != "." && name != ".." && !name.contains("/") &&
            Machine.singleLine(name, limit: 255)
    }
}
