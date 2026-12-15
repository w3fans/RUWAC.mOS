import Foundation
import Testing
@testable import RUWAC

struct MachineProfileTests {
    @Test func copiesEndpointSettingsWithFreshIdentityAndApproval() {
        var settings = MachineDetails()
        settings.connection = .both
        settings.rdp.host = "rdp.example.test"
        settings.rdp.trust = "pin-sha256:fixture"
        settings.ssh.savedPassword = true
        settings.inheritance = MachineGroup.Inheritance(connection: true, sshCredential: true, rdpCredential: true)
        let original = Machine(name: "Fixture", host: "ssh.example.test", details: settings)
        let copy = original.copyForEditing()
        #expect(copy.id != original.id)
        #expect(copy.name == "Fixture Copy")
        #expect(copy.host == original.host)
        #expect(copy.profile.rdp.host == settings.rdp.host)
        #expect(copy.profile.rdp.trust == nil)
        #expect(copy.profile.ssh.savedPassword != true)
        #expect(copy.profile.inheritance?.rdpCredential == false)
        #expect(copy.profile.inheritance?.sshCredential == false)
        #expect(original.profile.rdp.trust == "pin-sha256:fixture")
    }

    @Test func readsVersionOneBookmarksAndKeepsTheirIdentity() throws {
        let saved = Data(#"""
            {"id":"E7A676C1-42B2-448B-8164-D11E07FEF2ED","name":"Lab","host":"lab.example",
             "user":"dev","port":2222,"executable":"ruwac"}
            """#.utf8)
        let machine = try JSONDecoder().decode(Machine.self, from: saved)
        #expect(machine.profile.connection == .ssh)
        #expect(machine.profile.agents.enabled.isEmpty)
        #expect(machine.id.uuidString == "E7A676C1-42B2-448B-8164-D11E07FEF2ED")
        try machine.validate()
        #expect(try machine.sshArguments().suffix(4) == ["-l", "dev", "--", "lab.example"])
    }

    @Test func importsOnlyRemminaMetadataAndFindsPairedEndpoint() throws {
        let profile = try RemminaImport.parse("""
            [remmina]
            name=Workstation
            group=Team / Lab
            protocol=RDP
            server=[::1]:3390
            username=fixture
            labels=visual,test
            password=DO-NOT-IMPORT
            ssh_privatekey=/sensitive/key
            """, fallbackName: "Imported")
        #expect(profile.profile.rdp.host == "::1")
        #expect(profile.profile.rdp.port == 3390)
        #expect(profile.matches("team test"))
        let data = try JSONEncoder().encode(profile)
        let encoded = String(decoding: data, as: UTF8.self)
        #expect(!encoded.contains("DO-NOT-IMPORT"))
        #expect(!encoded.contains("/sensitive/key"))
        var paired = profile
        paired.details?.connection = .both
        #expect(RemminaImport.sameEndpoint(profile, paired))
        #expect(throws: DesktopError.self) {
            try RemminaImport.parse("[remmina]\nprotocol=RDP\nserver=desktop.example:bad", fallbackName: "Invalid")
        }
    }

    @Test func keepsAgentBootstrapOptInAndUsesTheExpectedBackend() throws {
        var machine = Machine(name: "Lab", host: "lab.example", user: "dev")
        var details = MachineDetails()
        details.agents.enabled = [.codex, .claude, .kimi]
        details.agents.sharedSession = "remote-review"
        machine.details = details
        let scripts = AgentScripts(bootstrap: { "BOOTSTRAP_FIXTURE" }, persistent: { "PERSISTENT_FIXTURE" })
        let persistent = try TerminalLaunch.agent(.codex, on: machine, scripts: scripts)
        let command = try #require(persistent.arguments.last)
        #expect(command.contains("PERSISTENT_FIXTURE"))
        #expect(command.contains("codex resume --all"))
        #expect(command.contains("remote-review"))
        #expect(!command.contains("BOOTSTRAP_FIXTURE"))
        #expect(persistent.arguments.contains("StrictHostKeyChecking=yes"))
        #expect(persistent.arguments.contains("ForwardAgent=no"))

        machine.details?.agents.installMissing = true
        machine.details?.agents.backend = .tmux
        let install = try TerminalLaunch.agent(.kimi, on: machine, scripts: scripts)
        let modular = try #require(install.arguments.last)
        #expect(modular.contains("new-session"))
        #expect(modular.contains("BOOTSTRAP_FIXTURE"))
        #expect(modular.contains("kimi --session"))
        #expect(!modular.contains("PERSISTENT_FIXTURE"))
    }

    @Test func preservesGNOMESignInAndIdentifiesOnlyExplicitGNOMEEndpoints() throws {
        let decoder = JSONDecoder()
        let old = try decoder.decode(RDPPreferences.self, from: Data("""
        {"host":"LAB.EXAMPLE","username":"service","domain":"","display":"Dynamic","fullscreen":false,
         "clipboard":false,"reconnect":true,"gnomeAutoLogin":true,"gnomeUsername":"operator"}
        """.utf8))
        #expect(old.serverMode == .gnomeRemoteLogin && old.assistsGNOMELogin)

        var sharing = old
        sharing.host = "lab.example"
        sharing.port = 3389
        sharing.server = .gnomeDesktopSharing
        #expect(old.gnomeEndpoint == sharing.gnomeEndpoint)
        #expect(!sharing.assistsGNOMELogin)
        #expect(try decoder.decode(RDPPreferences.self, from: JSONEncoder().encode(sharing)) == sharing)
        sharing.port = 3390
        #expect(old.gnomeEndpoint != sharing.gnomeEndpoint)
        sharing.server = .standard
        #expect(sharing.gnomeEndpoint == nil && !sharing.assistsGNOMELogin)
        #expect(RDPPreferences(host: "lab.example").gnomeEndpoint == nil)
    }

    @Test func nativeFrameDecodingRejectsInvalidDimensionsAndSizes() {
        #expect(RDPWire.image(Data([0, 1, 0, 1, 255, 1, 2, 0]))?.width == 1)
        #expect(RDPWire.image(Data([0, 1, 0, 2, 255, 1, 2, 0])) == nil)
        #expect(RDPWire.image(Data([255, 255, 0, 1, 255, 1, 2, 0])) == nil)
    }

    @Test func keepsIdentityPassphrasesAndServerPasswordsSeparate() throws {
        var machine = Machine(name: "Lab", host: "lab.example", details: MachineDetails())
        machine.details?.ssh.identityFile = "/tmp/test identity"
        #expect(try !machine.sshArguments().contains("UseKeychain=yes"))
        machine.details?.ssh.saveIdentityPassphrase = true
        let key = try machine.sshArguments()
        #expect(key.contains("UseKeychain=yes"))
        #expect(key.contains("BatchMode=yes"))
        #expect(key.contains("/tmp/test identity"))

        machine.details?.ssh.savedPassword = true
        let password = try machine.sshArguments()
        #expect(!password.contains("UseKeychain=yes"))
        #expect(password.contains("StrictHostKeyChecking=yes"))
        #expect(password.contains("KbdInteractiveAuthentication=no"))
        #expect(password.contains("PreferredAuthentications=password"))
    }
}
