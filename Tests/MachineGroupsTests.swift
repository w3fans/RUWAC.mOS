import Foundation
import Testing
@testable import RUWAC

struct MachineGroupsTests {
    @Test func resolvesNearestDefaultsForOnlyTheOptedInFeatures() throws {
        let parent = MachineGroup(path: "Studio", username: "parent", network: "Lab", gateway: "router.fixture",
                                  identityFile: "/tmp/fixture/id", useIdentityKeychain: true,
                                  knownHostsFile: "/tmp/fixture/known", jumpHost: "gateway-fixture",
                                  rdpCAFile: "/tmp/fixture/ca.pem", display: .native, clipboard: .manual)
        let child = MachineGroup(path: "Studio/West", username: "child", display: .fit, clipboard: .receive)
        var machine = Machine(name: "Fixture", host: "ssh.fixture", user: "explicit", details:
            MachineDetails(connection: .both, group: "Studio/West/Workstations",
                           inheritance: .init(connection: true, presentation: true),
                           network: "Explicit", rdp: RDPPreferences(host: "rdp.fixture", display: .dynamic)))
        let resolver = MachineGroupResolver(groups: [parent, child], machines: [machine])
        let effective = resolver.resolve(machine)
        #expect(effective.user == "explicit")
        #expect(effective.profile.rdp.username == "child")
        #expect(effective.profile.network == "Explicit" && effective.profile.gateway == "router.fixture")
        #expect(effective.profile.ssh.identityFile == "/tmp/fixture/id")
        #expect(effective.profile.ssh.saveIdentityPassphrase == true)
        #expect(effective.profile.ssh.knownHostsFile == "/tmp/fixture/known")
        #expect(effective.profile.ssh.jumpHost == "gateway-fixture")
        #expect(effective.profile.rdp.trust == "/tmp/fixture/ca.pem")
        #expect(effective.profile.rdp.display == .fit && effective.profile.rdp.sharing == .receive)
        #expect(machine.profile.ssh.identityFile.isEmpty && machine.profile.rdp.username.isEmpty)

        machine.details?.rdp.useSystemTrust = true
        machine.details?.inheritance?.presentation = false
        let overridden = resolver.resolve(machine)
        #expect(overridden.profile.rdp.trust == nil)
        #expect(overridden.profile.rdp.display == .dynamic && overridden.profile.rdp.sharing == .off)
        machine.details?.group = "Studio/Western"
        #expect(resolver.resolve(machine).profile.rdp.username == "parent")
        machine.details?.group = "Studios/West"
        #expect(resolver.resolve(machine) == machine)
        machine.details?.group = "Studio"
        machine.details?.inheritance = nil
        #expect(resolver.resolve(machine) == machine)
    }

    @Test func routesExplicitGroupCredentialsToTheDonorWithoutEncodingThem() throws {
        var donor = Machine(name: "Donor", host: "source.fixture", user: "account", details:
            MachineDetails(connection: .both, rdp: RDPPreferences(host: "source-desktop.fixture", username: "rdp")))
        donor.details?.ssh.savedPassword = true
        let recipient = Machine(name: "Recipient", host: "ssh.fixture", details:
            MachineDetails(connection: .both, group: "Studio/West", inheritance: .init(connection: true, sshCredential: true, rdpCredential: true),
                           rdp: RDPPreferences(host: "rdp.fixture")))
        let group = MachineGroup(path: "Studio", credentialProfile: donor.id)
        let resolver = MachineGroupResolver(groups: [group], machines: [donor, recipient])
        let configured = resolver.resolve(recipient)
        #expect(configured.id == recipient.id && configured.host == recipient.host && configured.user == donor.user)
        #expect(configured.profile.rdp.host == recipient.profile.rdp.host)
        #expect(configured.profile.rdp.username == donor.profile.rdp.username)
        #expect(SSHCredentials.samePasswordAccount(configured, donor))
        #expect(configured.groupCredentials?.rdpSource?.id == donor.id)
        #expect(configured.groupCredentials?.rdpSource?.settings.host == donor.profile.rdp.host)
        #expect(RDPKeychain.usesGroupServicePassword(for: configured, settings: configured.profile.rdp))
        var runtime = configured.profile.rdp
        runtime.username = "another-account"
        #expect(!RDPKeychain.usesGroupServicePassword(for: configured, settings: runtime))
        let serialized = try JSONEncoder().encode(configured)
        #expect(try JSONDecoder().decode(Machine.self, from: serialized).groupCredentials == nil)
        #expect(!String(decoding: serialized, as: UTF8.self).contains("source.fixture"))

        var desktopOnly = recipient
        desktopOnly.details?.connection = .remoteDesktop
        let target = SSHKeyAccess.Target(source: desktopOnly, resolve: resolver.resolve)
        let verified = SSHKeyAccess.Result(access: .verified,
            destination: .init(host: target.probe.host, account: "verified-key-user", port: 22))
        let paired = try #require(SSHKeyAccess.Addition(target: target, result: verified).applying(to: desktopOnly))
        let pairedEffective = resolver.resolve(paired)
        #expect(paired.profile.inheritance?.sshCredential == false)
        #expect(pairedEffective.groupCredentials?.sshAccount == nil && pairedEffective.groupCredentials?.sshIssue == nil)
        #expect(pairedEffective.groupCredentials?.rdpSource?.id == donor.id)

        let missing = MachineGroupResolver(groups: [group], machines: [recipient]).resolve(recipient)
        #expect(throws: DesktopError.self) { try missing.sshArguments() }
        #expect(throws: DesktopError.self) { try RDPKeychain.servicePassword(for: missing, settings: missing.profile.rdp) }
    }

    @Test func groupEditsMoveDuplicateAndRestoreTheCatalogWithUndo() throws {
        let suite = "MachineGroupsTests.\(UUID())"
        let preferences = try #require(UserDefaults(suiteName: suite))
        defer { preferences.removePersistentDomain(forName: suite) }
        let store = MachineLibraryStore(preferences: preferences)
        let parent = MachineGroup(path: "Studio")
        let child = MachineGroup(path: "Studio/New")
        try store.editGroups(.save(parent, previous: nil))
        try store.editGroups(.save(child, previous: nil))
        var machine = Machine(name: "Workstation", host: "ssh.fixture",
                              details: MachineDetails(group: "Studio/New/Team", inheritance: .init(connection: true)))
        machine.details?.ssh.savedPassword = true
        store.edit { $0.append(machine) }
        var renamed = parent
        renamed.path = "Renamed"
        try store.editGroups(.save(renamed, previous: parent))
        #expect(store.loadGroups()?.first(where: { $0.id == child.id })?.path == "Renamed/New")
        #expect(store.effectiveMachines().first?.profile.group == "Renamed/New/Team")
        store.undoOrRedo()
        #expect(store.loadGroups()?.contains(parent) == true)
        #expect(store.effectiveMachines().first?.id == machine.id)
        #expect(store.effectiveMachines().first?.profile.group == machine.profile.group)
        store.undoOrRedo()

        let duplicate = MachineGroup(path: "Copied")
        try store.editGroups(.duplicate(duplicate, original: renamed))
        let copied = try #require(store.effectiveMachines().first { $0.profile.group == "Copied/New/Team" })
        #expect(copied.id != machine.id && copied.profile.ssh.savedPassword != true)
        #expect(store.loadGroups()?.contains(where: { $0.path == "Copied/New" && $0.id != child.id }) == true)
        #expect(throws: DesktopError.self) { try store.editGroups(.delete(duplicate, openMachines: [copied.id])) }
        #expect(store.effectiveMachines().contains(where: { $0.id == copied.id }))
        try store.editGroups(.delete(duplicate, openMachines: []))
        #expect(store.effectiveMachines().map(\.id) == [machine.id])
        store.undoOrRedo()
        #expect(store.effectiveMachines().contains(where: { $0.id == copied.id }))
        #expect(store.loadGroups()?.contains(duplicate) == true)
    }

    @MainActor
    @Test(.enabled(if: ProcessInfo.processInfo.environment["RUWAC_WINDOW_FIXTURE_PLIST"] != nil))
    func restoresGroupedFixturesAndConnectsWithInheritedKeyTrustAndAccount() async throws {
        let file = try #require(ProcessInfo.processInfo.environment["RUWAC_WINDOW_FIXTURE_PLIST"])
        let fixture = try PropertyListDecoder().decode([String: Data].self, from: Data(contentsOf: URL(filePath: file)))
        let metadata = try #require(fixture[MachineLibraryStore.libraryKey])
        let original = try #require(try JSONDecoder().decode([Machine].self, from: metadata).first)
        let group = MachineGroup(path: "Fixtures", username: original.user, identityFile: original.profile.ssh.identityFile,
                                 knownHostsFile: original.profile.ssh.knownHostsFile, display: .fit, clipboard: .manual)
        let desktopGroup = MachineGroup(path: "Fixtures/Desktop", username: original.profile.rdp.username,
                                        display: .fit, clipboard: .manual)
        var input = original
        input.user = ""
        input.details?.group = "Fixtures/Desktop"
        input.details?.inheritance = .init(connection: true, presentation: true)
        input.details?.ssh = SSHPreferences()
        input.details?.rdp.username = ""
        let resolver = MachineGroupResolver(groups: [group, desktopGroup], machines: [input])
        let shellGroup = MachineGroup(path: "Fixtures/Desktop", username: original.user, display: .fit, clipboard: .manual)
        let shellResolver = MachineGroupResolver(groups: [group, shellGroup], machines: [input])
        let ssh = SSHKeyAccess.Target(source: input, resolve: shellResolver.resolve)
        let check = try await SSHKeyAccess(configurationFile: "/dev/null").check(ssh.probe)
        #expect(check.access == .verified)
        let folder = try await FileTransfers.listDirectory("~", on: ssh.probe)
        #expect(folder.entries.contains { $0.name == "window-move-marker.txt" })

        let record = SavedWorkspace.Tab(kind: .desktop, title: "Generated group desktop", machine: input.id)
        let layout = SavedWorkspace(name: "Generated review", tabs: [record], selected: record.id)
        let inventory = WorkspaceInventory()
        defer { inventory.closeConnections() }
        inventory.apply(layout, machines: resolver.effectiveMachines)
        let tab = try #require(inventory.tabs.first)
        guard case .remoteDesktop(let desktop, autoConnect: false) = tab.content else { throw DesktopError.invalidReply }
        #expect(desktop.profile.rdp.username == original.profile.rdp.username)
        #expect(desktop.profile.rdp.display == .fit && desktop.profile.rdp.sharing == .manual)
        #expect(desktop.profile.rdp.trust == original.profile.rdp.trust)
        let worker = try #require(tab.state.desktop)
        try worker.start(settings: desktop.profile.rdp, password: "generated-local-only")
        let deadline = ContinuousClock.now + .seconds(8)
        while worker.frame == nil && ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(30))
        }
        #expect(worker.frame != nil)
    }
}
