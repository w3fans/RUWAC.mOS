# RUWAC.mOS

RUWAC for macOS uses the Fedora terminal engine, Remote Desktop transport and durable file-transfer workflows with a native Mac interface. The transfer port follows the Fedora 0.4.87 reference. The Mac port identifier is 0.6.28m1. Apple bundle fields carry the numeric upstream version and a monotonic build number.

Use **New RDP** in the header to add an RDP machine. With an RDP tab selected, choose **Fit to Window** in the header or **View → Fit Remote Desktop to Window**. New RDP profiles default to Fit to Window. Choose **Copy Machine** while editing a saved machine to start a new draft.

Choose **RUWAC → About RUWAC** to see the running Mac version and build number. The bundled CLI prints the exact Mac version with `ruwac -v`. The expanded `ruwac --version` option reports the upstream engine version.

Press **Option-M** to toggle the Machines sidebar. Pin it beside the workspace or use it as an overlay. Drag its right edge to resize it. Open **Machines → Manage Machines…** to edit the library. Save SSH and Remote Desktop endpoints independently on one machine. Search by name, group, endpoint or tag, filter favorites and recent connections, and preview Remmina metadata before importing. Existing Mac SSH bookmarks retain their identities.

From a saved machine in **Machines**, choose **Import Remmina Password…** to copy a selected SSH or RDP service password into Keychain. Choose the saved Linux SSH source and the Remmina file on that source. The source needs Python 3 and access to its Secret Service through `secret-tool`.

To migrate several passwords, select multiple files or a folder in **Import Remmina**, then enable **Include saved passwords from Linux Secret Service**. Choose the source and the Linux directory containing the reviewed filenames. The review identifies eligible new and existing profiles before copying.

- Open local and SSH terminals, attach to persistent sessions, and inspect saved output. Closing a terminal tab detaches it.
- When a workspace terminal finishes, its last screen stays available to copy. Use **Recreate** to repeat its known launch, **New Terminal** to keep the old view and open a local shell, or **New & Close** to replace the ended view in place. A saved workspace can reopen the ended history.
- Hold Left Option to reveal tab shortcuts. Option-1 through Option-0 select the first ten tabs. Tap the same digit twice within 800 ms for tabs 11 through 20.
- Turn on **Compact Tabs** or **Two Tab Rows** in the Workspace menu. Tap Right Option or use the **Map Keys** button to send Option-digit combinations to the focused terminal or RDP session. Left Option-M still opens Machines, and macOS system shortcuts stay with the Mac.
- Use Split and Views to combine terminal, RDP and machine workspace views side by side or above and below. Drag a divider to resize the views or separate them back into tabs.
- Drag a tab onto another RUWAC window to move it there, or drag it outside its window to detach it. The tab menu offers the same actions. Split and Views also lets you move one focused view.
- Save a named workspace from the Workspace menu. In the saved workspace picker, open missing tabs, restore the saved layout, or open it in a new window and continue any matching live terminal, Files and RDP views there. On launch, RUWAC reopens the main and detached windows. Saved remote workspaces, Files and RDP tabs that need a new connection wait for you to connect.
- Right-click **+** or a terminal for **Recent SSH Connections**, **Saved SSH Hosts**, and **Add Terminal Machine…**. Use **Add Agent Machine…** in Agents for the same alias-only setup with a provider.
- Press **Option-A** to open Agents, launch an enabled provider on a saved SSH host, or reopen a previously launched agent session.
- Open **RUWAC → Settings** to change the terminal font, size, line spacing, or color scheme while sessions are running.
- Launch configured Codex, Claude Code or Kimi commands over SSH. Choose RUWAC, Screen, tmux or a direct session. An opt-in bootstrap installs a missing provider for the remote user when a new process needs it. Provider authentication happens in its own terminal.
- Use **Install / Update Remote RUWAC CLI…** in Machines to open the installer on a saved Linux host. The agent settings also offer an opt-in update check before launching a persistent RUWAC agent. Fedora's package route may prompt for sudo.
- Configure a separate SSH identity, known hosts file or jump host. macOS OpenSSH can remember the identity passphrase in Keychain after an interactive connection. A server password uses a separate Keychain entry scoped to the endpoint.
- Choose **Authorize SSH Public Key…** to review the account and fingerprint before authorizing a saved identity. The remote account needs Python 3 and write access to its standard SSH authorization file.
- Open Remote Desktop in a native RUWAC tab. The client checks system trust, a configured CA or the fingerprint approved for that endpoint before sending credentials. Service and optional GNOME passwords can be stored separately in Keychain.
- Use dynamic resolution or fit, native and stretch display modes. Text and PNG clipboard sharing can be off, manual, send-only, receive-only or bidirectional. GNOME sign-in assistance requires a recognized greeter after a verified GNOME handover.
- **SSH Terminal** opens an SSH connection directly from the terminal tab. Restored SSH tabs wait for you to connect.
- Open Files from Machines for native SFTP browsing and resumable uploads and downloads up to 32 GiB. Pending Transfers shows paused copies and recovery jobs. Resume checks the original host key, source and retained contents before publishing the destination. Local pickers attach to the window that owns Files. After a verified download or directory copy, choose **Show in Finder** to select the completed item.
- Staged rsync copies regular files and folders over verified key or agent SSH. Rsync 3.4 or newer is required on both systems. Select replacement explicitly for existing destinations. Pending Transfers can recover an interrupted replacement.
- Control-click or Command-click a terminal web link to open it. A single local terminal pane also supports absolute file paths and labeled file links.
- The Files workspace also supports guarded UTF-8 edits, renames, and creating and removing empty folders over SSH. Web Preview uses a loopback-only SSH tunnel.
- In a RUWAC terminal, use **Attach PNG…** or **Attach Clipboard Image** to add an image to a ready Codex or Claude Code draft. For a multi-pane session or a remote RUWAC session, select the pane in Sessions and open its terminal first. Remote images use the machine’s verified SSH connection. A local nested RUWAC client can claim the image for its own selected draft. Review the draft before submitting it.

In **Sessions**, enable **Controller-owned sizing** when creating a shared session. Attachments start as viewers. In a local attachment, use **Sizing Control…** to open a confirmation for taking or releasing control. For an SSH attachment, **Sizing Commands…** lists the terminal commands. In the bundled terminal, press Y to confirm a takeover or Return to cancel. If ownership changes while the prompt is open, open a fresh confirmation. A viewer can resize its Mac window without changing other clients’ terminals.

When an older engine still has open work, the Mac routes new local terminals to the current engine, including after an update that keeps the same Fedora version. Choose **Workspace → Open Updated Engine** from a regular window to open the updated engine in its own workspace. Choosing it again brings that workspace forward. **Local Sessions** lists active sessions and available saved history, with each known engine revision. Choose **Open Saved History** to inspect a stopped session on its original socket. Browsing the list leaves stopped engines dormant. Saved workspaces reopen terminals on their original sockets. If an engine has stopped, opening its saved tab restores the available checkpoint as ended history. Choose **Recreate** to run a known command again.

The bundled CLI opens the native Mac app with \`ruwac gui\`. Add \`--session SESSION_ID\` to attach a running session, or run \`ruwac engine gui\` to open a workspace on a separate engine. Explicit engine and session launches open a fresh workspace without replacing the regular window layout.

## Workspace automation

While the Mac app is open, the bundled `ruwac` CLI can inspect views, discover saved SSH and RDP endpoints, and follow workspace events. Pass the app’s engine socket path to select its companion GUI socket. These commands work with the GUI alone.

~~~sh
cli="/Applications/RUWAC.app/Contents/Helpers/ruwac"
engine_socket="/tmp/ruwac-macos-$(id -u)/control.sock"
"$cli" --socket "$engine_socket" workspace describe --json
"$cli" --socket "$engine_socket" workspace list --json
"$cli" --socket "$engine_socket" host list --json
~~~

Enable **Allow automation to change workspace focus** in the Workspace menu to focus views or save, open and restore named workspaces through the CLI. **Allow automation to control RDP connections** separately permits opening an existing RDP profile and reconnecting or disconnecting its views. RDP connections use the profile’s Keychain credential and certificate settings. Both permissions reset when RUWAC closes.

Automation clients can use `gui-request` with `workspace.openWindow` to open a saved layout in a new window. For `workspace.save`, `workspace.open`, `workspace.restore`, and `workspace.openWindow`, an `idempotency_key` in the request reuses the original result for identical method and parameters while the same app instance is running.

Select text with the mouse in a RUWAC terminal, then middle-click or choose **Paste Selection** in another RUWAC terminal. This uses a selection held by RUWAC. The usual Copy and Paste commands use the macOS clipboard.

Enable **Receive selection offers** in the Workspace menu to accept `clipboard.primary.offer` requests from the same-user GUI socket. RUWAC accepts up to 128 KiB of UTF-8 text while one of its windows has focus. An incoming offer expires when that window loses focus or reception is turned off. Paste Selection is a separate user action.

To share mouse selections with a Linux RDP desktop, configure **Linux Mouse Selection** for the machine. Use the SSH account that owns the remote desktop, its optional SSH port and the exact Wayland display. The connection uses the existing verified OpenSSH key route and follows the endpoint’s clipboard direction. Xwayland observation on the Linux host provides incoming selections.

Choose **GNOME Remote Login** or **GNOME Desktop Sharing** under the machine’s **Server type**. Starting a second connection to the same GNOME endpoint replaces the earlier connection, including when it is in another window. Use **Standard RDP** for Windows and other servers.

Choose **Authorize Selection Connection** under **Display Actions** and approve it in the remote GNOME desktop when the native companion requests approval. The legacy Linux receiver instead needs its focused RUWAC window and mouse-selection reception enabled. Select text, focus the RDP view, and middle-click. RUWAC waits for the receiver before forwarding the click. The regular macOS clipboard keeps its normal Copy and Paste behavior.

## Build

The [contribution guide](CONTRIBUTING.md) describes reproducible verification and the exact-source and exact-artifact receipts.

Use a dedicated Mac build directory with Xcode, XcodeGen, the Xcode Metal Toolchain, and Rust with the Apple silicon and Intel macOS targets. SwiftTerm 1.18.0 and the Rust dependencies are locked. The app contains native terminal, RDP and transfer helpers.

Build and package the helpers, then provide their directory to Xcode.

~~~sh
bash Distribution/build-native-helpers.sh "$PWD/.artifacts/Helpers"
xcodegen generate
workspace=RUWACMac.xcodeproj/project.xcworkspace
mkdir -p "$workspace/xcshareddata/swiftpm"
cp Package.resolved "$workspace/xcshareddata/swiftpm/Package.resolved"
xcodebuild test -project RUWACMac.xcodeproj -scheme RUWACMac \
  -onlyUsePackageVersionsFromResolvedFile RUWAC_NATIVE_HELPERS_DIR="$PWD/.artifacts/Helpers"
~~~

The Rust RDP fixture exercises real TLS and NLA, generated desktop frames, keyboard and pointer input, resizing and clipboard transfers. The macOS engine fixture uses a private daemon and generated PTY. The transfer loopback fixture in NativeFiles exercises SFTP pause and resume, rsync in both directions and recovery after an interrupted commit against an isolated OpenSSH server.

The canvas selection fixture uses the server built by `NativeRDP/tests/build-loopback-fixture.sh`. Its test-only decoder records absolute middle-button presses and releases. The test sends AppKit mouse events through the bundled native RDP helper and checks the server receipt against SSH confirmation and focus loss.

The optional `Tests/live-provider-draft.py` check takes `--ruwac` and `--claude` paths. It attaches generated PNGs to the installed Claude Code client directly and through a nested RUWAC terminal. It uses a temporary workspace and a loopback gateway and verifies that no request is submitted.

## Distribution

The Homebrew cask installs the current Developer ID-signed and notarized Mac release. The cask version includes the Mac revision suffix.

~~~sh
brew tap w3fans/ruwac https://github.com/w3fans/RUWAC.mOS.git
brew trust --cask w3fans/ruwac/ruwac
brew install --cask w3fans/ruwac/ruwac
~~~

Omit the trust command on older Homebrew versions that predate it. For a release, sign the app and its native helpers, submit it for Apple notarization, and staple the ticket. Run the distribution packaging script to verify signature, ticket and Gatekeeper acceptance before producing the ZIP and checksum.
