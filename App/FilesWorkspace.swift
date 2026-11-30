import AppKit
import SwiftUI

struct FilesWorkspace: View {
    let machine: Machine
    let transfers: FileTransfers
    let savedDirectory: (String) -> Void
    let window: () -> NSWindow?
    @State private var directory: RemoteDirectory?
    @State private var path: String
    @State private var request: FileRequest
    @State private var issue: String?
    @State private var loading = true
    @State private var transfer = false
    @State private var transferIssue: String?
    @State private var editing: RemoteTextEdit?
    @State private var nameAction: RemoteNameAction?
    @State private var newName = ""
    @State private var removal: FileRemoval?
    @State private var copy: FileTransferCopy?
    @State private var showPending = false
    @State private var discardJob: FileTransferJob?

    private var busy: Bool { transfer || transfers.busy }

    init(machine: Machine, transfers: FileTransfers, startingAt path: String = "~",
         window: @escaping () -> NSWindow?, savedDirectory: @escaping (String) -> Void = { _ in }) {
        self.machine = machine
        self.transfers = transfers
        self.savedDirectory = savedDirectory
        self.window = window
        _path = State(initialValue: path)
        _request = State(initialValue: FileRequest(path: path))
    }

    var body: some View {
        VStack(spacing: 0) {
            HStack {
                Button("Parent Directory", systemImage: "arrow.up") {
                    if let directory { request = FileRequest(path: directory.parent) }
                }.labelStyle(.iconOnly).disabled(directory == nil || directory?.path == directory?.parent)
                TextField("Remote directory", text: $path).onSubmit { request = FileRequest(path: path) }
                Button("Go") { request = FileRequest(path: path) }
                if let directory {
                    Menu {
                        Button("Upload by SFTP…") { upload(in: directory, method: .sftp) }
                        Button("Copy to Server with Rsync…") { upload(in: directory, method: .rsync) }
                        Button("New Folder…") {
                            newName = ""
                            nameAction = .folder(directory)
                        }
                    } label: { Label("File Actions", systemImage: "ellipsis.circle") }
                    .fixedSize()
                    .disabled(busy)
                }
                Button("Pending Transfers", systemImage: "clock.arrow.circlepath") {
                    showPending = true
                    if !busy { transfers.start(.list, on: machine) }
                }
                .labelStyle(.iconOnly).help("Pending Transfers")
            }.padding(12)
            Divider()
            contents
            if transfer { ProgressView("Working…").padding(8) }
            transferStatus
        }
        .task(id: request) {
            issue = nil
            loading = true
            do {
                let value = try await FileTransfers.listDirectory(request.path, on: machine)
                try Task.checkCancellation()
                directory = value
                path = value.path
                savedDirectory(value.path)
            } catch where !Task.isCancelled { issue = error.localizedDescription }
            catch { return }
            loading = false
        }
        .sheet(item: $editing) { edit in
            RemoteTextEditor(edit: edit, remote: RemoteFiles(machine: machine)) {
                editing = nil
                request = FileRequest(path: path)
            }
        }
        .sheet(item: $copy) { request in
            FileTransferConfirmation(copy: request) { approved in
                copy = nil
                startNative(.copy(approved))
            }
        }
        .sheet(isPresented: $showPending) { pendingTransfers }
        .sheet(item: $nameAction) { action in
            VStack(alignment: .leading, spacing: 14) {
                Text(action.title).font(.title2.bold())
                TextField("Name", text: $newName).textFieldStyle(.roundedBorder)
                HStack {
                    Spacer()
                    Button("Cancel") { nameAction = nil }.keyboardShortcut(.cancelAction)
                    Button("Apply") {
                        let name = newName.trimmingCharacters(in: .whitespacesAndNewlines)
                        guard FileTransferPicker.validName(name) else {
                            transferIssue = "Enter a single file name."
                            return
                        }
                        nameAction = nil
                        runTransfer {
                            let remote = RemoteFiles(machine: machine)
                            switch action {
                            case .folder(let directory):
                                try await remote.createDirectory(directory.appending(name))
                            case .rename(let path):
                                try await remote.rename(path, to: name)
                            }
                        }
                    }.keyboardShortcut(.defaultAction)
                }
            }
            .padding(20).frame(width: 380)
        }
        .confirmationDialog("Remove Remote Item?", isPresented: Binding(get: { removal != nil }, set: { if !$0 { removal = nil } })) {
            if let removal {
                Button("Remove \(removal.name)", role: .destructive) {
                    self.removal = nil
                    runTransfer { try await RemoteFiles(machine: machine).remove(removal.path) }
                }
            }
            Button("Cancel", role: .cancel) {}
        } message: { Text("Folders must be empty before they can be removed.") }
        .alert("File Operation Failed", isPresented: Binding(get: { transferIssue != nil }, set: { if !$0 { transferIssue = nil } })) {
            Button("OK") { transferIssue = nil }
        } message: { Text(transferIssue ?? "") }
    }

    @ViewBuilder private var contents: some View {
        if loading {
            ProgressView("Loading directory…").frame(maxWidth: .infinity, maxHeight: .infinity)
        } else if let issue {
            StatusPanel(title: "Directory Unavailable", message: issue) { request = FileRequest(path: path) }
        } else if let directory {
            if directory.entries.isEmpty { ContentUnavailableView("Empty Directory", systemImage: "folder") }
            else { List(directory.entries) { entry in fileRow(entry, in: directory) } }
            if directory.truncated {
                Text("Showing the first 1,000 entries.").font(.caption).foregroundStyle(.secondary).padding(8)
            }
        }
    }

    private func fileRow(_ entry: RemoteFile, in directory: RemoteDirectory) -> some View {
        HStack {
            Label(entry.name, systemImage: entry.directory ? "folder" : entry.link ? "link" : "doc")
            Spacer()
            if let size = entry.size {
                Text(ByteCountFormatter.string(fromByteCount: Int64(size), countStyle: .file)).foregroundStyle(.secondary)
            }
            if entry.directory {
                Button("Open") { request = FileRequest(path: directory.appending(entry.name)) }
                    .accessibilityLabel("Open folder \(entry.name)")
            } else if entry.size != nil {
                Button("Download", systemImage: "arrow.down.circle") { download(entry, in: directory, method: .sftp) }
                    .labelStyle(.iconOnly)
                    .accessibilityLabel("Download \(entry.name)")
                    .help("Download \(entry.name)").disabled(busy)
            }
            if entry.directory || entry.link || entry.size != nil {
                Menu {
                    if entry.directory || entry.size != nil {
                        Button("Copy to Mac with Rsync…") { download(entry, in: directory, method: .rsync) }
                    }
                    if let size = entry.size, size <= 1_048_576 {
                        Button("Edit Text…") { edit(entry, in: directory) }
                    }
                    Button("Rename…") {
                        newName = entry.name
                        nameAction = .rename(directory.appending(entry.name))
                    }
                    Button("Remove…", role: .destructive) {
                        removal = FileRemoval(name: entry.name, path: directory.appending(entry.name))
                    }
                } label: { Label("Actions for \(entry.name)", systemImage: "ellipsis") }
                .fixedSize()
                .disabled(busy)
            }
        }
    }

    private func download(_ entry: RemoteFile, in directory: RemoteDirectory, method: FileTransferCopy.Method) {
        presentPicker(.download(method, directory, entry))
    }

    private func edit(_ entry: RemoteFile, in directory: RemoteDirectory) {
        runTransfer(refresh: false) {
            let file = directory.appending(entry.name)
            let content = try await RemoteFiles(machine: machine).readText(file)
            editing = RemoteTextEdit(name: entry.name, path: file, text: content.text, digest: content.digest)
        }
    }

    private func upload(in directory: RemoteDirectory, method: FileTransferCopy.Method) {
        presentPicker(.upload(method, directory))
    }

    private func presentPicker(_ picker: FileTransferPicker) {
        guard !busy, let owner = window(), owner.attachedSheet == nil else { return }
        do {
            let panel = try picker.makePanel()
            guard window() === owner else { return }
            picker.present(panel, in: window) { outcome in
                guard !busy else { return }
                switch outcome {
                case .success(let selected): copy = selected
                case .failure(let error): transferIssue = error.localizedDescription
                }
            }
        } catch {
            guard window() === owner else { return }
            transferIssue = error.localizedDescription
        }
    }

    private func startNative(_ action: FileTransfers.Action) {
        guard !busy else { return }
        transfers.start(action, on: machine) { request = FileRequest(path: path) }
    }

    @ViewBuilder private var transferStatus: some View {
        if transfers.busy {
            HStack {
                ProgressView().controlSize(.small)
                Text(transfers.pausing ? "Pausing…" :
                        ByteCountFormatter.string(fromByteCount: Int64(clamping: transfers.bytes), countStyle: .file))
                Spacer()
                Button("Pause") { transfers.pause() }.disabled(transfers.pausing)
            }.padding(8)
        } else if let message = transfers.issue ?? transfers.message {
            HStack {
                Text(message).textSelection(.enabled).font(.caption)
                if transfers.completedDownload != nil {
                    Button("Show in Finder") { transfers.revealCompletedDownload() }
                }
            }.padding(8)
        }
    }

    private var pendingTransfers: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                Text("Pending Transfers").font(.title2.bold())
                Spacer()
                Button("Refresh", systemImage: "arrow.clockwise") { transfers.start(.list, on: machine) }
                    .labelStyle(.iconOnly).disabled(busy)
                Button("Done") { showPending = false }.keyboardShortcut(.cancelAction)
            }
            if transfers.jobs.isEmpty {
                ContentUnavailableView("No Pending Transfers", systemImage: "tray")
            } else {
                List(transfers.jobs) { job in
                    VStack(alignment: .leading) {
                        Text(job.displayPath).lineLimit(2).textSelection(.enabled)
                        let description = job.kind == .sftp ? "SFTP" : "Rsync recovery"
                        Text("\(description) · \(job.phase)").font(.caption).foregroundStyle(.secondary)
                        if !job.eligible {
                            Text("Restore this job’s original SSH settings to continue.").font(.caption)
                        }
                        HStack {
                            if job.kind == .sftp {
                                Button("Resume") { startNative(.resume(job.id)) }
                                Button("Discard Partial…") { discardJob = job }
                            } else {
                                Button("Recover Destination") { startNative(.recover(job.id)) }
                            }
                        }.disabled(busy || !job.eligible)
                    }.padding(.vertical, 4)
                }
            }
            transferStatus
        }
        .confirmationDialog("Discard this partial transfer?", isPresented:
                Binding(get: { discardJob != nil }, set: { if !$0 { discardJob = nil } })) {
            if let job = discardJob {
                Button("Discard Partial Transfer", role: .destructive) {
                    discardJob = nil
                    startNative(.discard(job.id))
                }
            }
        }
        .padding(16).frame(width: 620, height: 420)
    }

    private func runTransfer(refresh: Bool = true, _ action: @escaping @MainActor () async throws -> Void) {
        guard !busy else { return }
        transfer = true
        Task {
            defer { transfer = false }
            do {
                try await action()
                if refresh { request = FileRequest(path: path) }
            } catch { transferIssue = error.localizedDescription }
        }
    }
}

private struct FileTransferConfirmation: View {
    @Environment(\.dismiss) private var dismiss
    @State var copy: FileTransferCopy
    let start: (FileTransferCopy) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text(copy.title).font(.title2.bold())
            LabeledContent("Destination", value: copy.destination).textSelection(.enabled)
            Toggle(copy.method == .rsync ? "Replace the entire existing destination" : "Replace an existing regular file",
                   isOn: $copy.overwrite)
            HStack {
                Spacer()
                Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction)
                Button("Start Copy") { start(copy) }.keyboardShortcut(.defaultAction)
            }
        }.padding(20).frame(width: 500)
    }
}

private struct FileRequest: Hashable { let path: String; let id = UUID() }

private struct FileRemoval {
    let name: String
    let path: String
}

private enum RemoteNameAction: Identifiable {
    case folder(RemoteDirectory), rename(String)

    var id: String {
        switch self {
        case .folder(let directory): "folder:\(directory.path)"
        case .rename(let path): "rename:\(path)"
        }
    }

    var title: String {
        switch self {
        case .folder: "New Folder"
        case .rename: "Rename Remote File"
        }
    }
}

private struct RemoteTextEdit: Identifiable {
    var id: String { path }
    let name: String
    let path: String
    let text: String
    let digest: String
}

private struct RemoteTextEditor: View {
    @Environment(\.dismiss) private var dismiss
    @State private var content: String
    @State private var issue: String?
    @State private var writing = false
    let edit: RemoteTextEdit
    let remote: RemoteFiles
    let saved: () -> Void

    init(edit: RemoteTextEdit, remote: RemoteFiles, saved: @escaping () -> Void) {
        self.edit = edit
        self.remote = remote
        self.saved = saved
        _content = State(initialValue: edit.text)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            Text(edit.name).font(.title2.bold())
            TextEditor(text: $content).font(.system(.body, design: .monospaced)).border(.quaternary)
            if let issue { Text(issue).foregroundStyle(.red) }
            HStack {
                Spacer()
                Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction).disabled(writing)
                Button("Save") {
                    writing = true
                    Task {
                        defer { writing = false }
                        do {
                            try await remote.save(content, to: edit.path, expected: edit.digest)
                            saved()
                        } catch { issue = error.localizedDescription }
                    }
                }.keyboardShortcut(.defaultAction).disabled(writing || content == edit.text)
            }
        }
        .padding(15)
        .frame(width: 660, height: 470)
        .interactiveDismissDisabled(writing)
    }
}
