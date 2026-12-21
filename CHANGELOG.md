# Changelog

## Unreleased

- Show the full Mac version and Apple build in About RUWAC. The CLI reports the Mac revision with `-v`.
- Keep query links intact when copying wrapped terminal text with the shared engine.

- Adopt the Fedora 0.6.27 shared Rust engine, including updated terminal selection, guarded clipboard delivery, SSH attachment cleanup, and explicit activation of the installed engine.
- Add New RDP, Terminal, Files, and Agents actions to the workspace header. Use the same application artwork as Linux.
- Default new RDP connections to Fit to Window and offer the action from the header and View menu.
- Copy Machine opens a new draft with a fresh identity. The copy asks for its own endpoint certificate approval and credentials.

- Add opt-in live Fedora GNOME Remote Desktop verification for the native window move and subsequent resize.

- Add optional native acceptance against an actual Fedora Secret Service through host-key-pinned OpenSSH.

## 0.4.99m1

- Use the shared Fedora COPR and preserve the installed package set and running sessions when checking or applying remote updates.
- Reuse adjacent terminal palette entries while preserving their rendering and history.
- Scope queued RDP controls to the active connection and preserve live views through reconnection and window moves.
- Expand native protocol, file transfer, and desktop acceptance coverage.

## 0.4.95m2

- Keep Files transfers and terminal image attachment available when macOS cannot create the native Open dialog. Report the error and leave the existing workspace open.

## 0.4.95m1

- Preserve historical colors and text attributes when scrolling in an attached RUWAC terminal.

- Make the live terminal's visible output available to VoiceOver, including Unicode text and line navigation.
- Identify the machine or file associated with repeated sidebar and Files actions in accessibility labels.

## 0.4.94m4

- Check Fedora COPR upgrades through sudo when DNF5 system package state requires administrator access.
- Check both installed RUWAC packages for upgrades while restricting dependencies to Fedora repositories.

## 0.4.94m3

- Send Dynamic Remote Desktop scaling updates when display density changes, even at the same window size.
- Expose the connected Remote Desktop framebuffer as a named image to macOS accessibility tools.

## 0.4.94m2

- Attach native Files upload and download pickers to their workspace window.
- Show completed local SFTP and staged rsync downloads in Finder, including resumed SFTP downloads.

## 0.4.94m1

- Adopt Fedora terminal subscriptions that release disconnected clients when the engine is idle.
- Reuse terminal render palette entries without repeatedly allocating their text.

- Toggle the searchable Machines sidebar with Option-M. Pin it beside the workspace, resize it, or use Escape to close the overlay.
- Open saved terminals, Files, Remote Desktop and configured agents from the sidebar.

## 0.4.92m8

- Open recent or saved SSH hosts from terminal and new-terminal context menus.
- Add a terminal or agent machine from an OpenSSH alias, with separate Save and Save & Connect actions.

## 0.4.92m7

- Add the Option-A Agents picker for saved hosts and previously launched agent sessions.
- Add terminal font, size, line-spacing, and Fedora color scheme settings.

## 0.4.92m6

Mac source preview based on Fedora RUWAC 0.4.92, Apple build 28.

- Authorize a saved SSH public key from Machines after reviewing the destination and fingerprint.
- Add remote Linux RUWAC CLI setup in Machines and an opt-in update check before persistent agent launches.
- Include reviewed Linux Secret Service passwords when importing a batch of Remmina profiles.
- Copy a selected Remmina SSH or RDP password from an authenticated Linux keyring source into Keychain.
- Manage nested network groups in Machines and opt into inherited connection, display, clipboard, and credential settings.
- Integrate Fedora 0.4.92 checkpoint scrollback reuse and the updated RDP authentication dependencies.
- Check public-key SSH login from Machines and add reviewed SSH endpoints to RDP-only profiles.
- Review and import a selection or folder of Remmina profiles in one undoable Machines edit. The review shows duplicates and skipped files.
- Align the native Files helper lockfile with the Fedora 0.4.91 engine for locked builds.
- Open terminal scrollback in selection mode from the terminal context menu or the Workspace menu.
- Undo or redo the last edit in Machines, including removing or importing a profile. Existing connections and Keychain entries stay in place.
- Open the updated engine in a separate Mac workspace from the Workspace menu and reuse that workspace on repeated requests.
- Add compact tabs, two tab rows, contextual shortcut hints, and a window-local Map Keys mode for terminal and RDP input.
- Discover stopped sessions in Local Sessions and open their saved history on demand.
- Reopen saved terminal views from their original engine checkpoints after shutdown. Restored output is read-only until the user explicitly starts a new terminal.
- Route new Mac terminals to the installed or newer engine revision while preserving existing sockets, processes, and workspace routes.
- Retain the final terminal output and provide actions to recreate, open a new terminal, or replace the ended view in place.
- Recognize the current Codex composer so PNGs can be added to a draft in local and nested RUWAC terminals.
- Open local terminal file paths and labeled links with Control-click or Command-click. Web links remain available in SSH terminals.
- Connected the bundled GUI commands to the native Mac app. Requested sessions and separate engine workspaces open on their selected socket without replacing the regular workspace layout.
- Route new Mac terminals to the current engine while preserving existing work. Local Sessions lists both engines, and saved terminal views reopen on the engine that owns the session.
- Added a Sizing Control button for local shared terminals and a takeover confirmation that expires when ownership changes.
- Added controller-owned sizing to the Mac Sessions view. New attachments start as viewers, and an attached terminal can explicitly take or release control of the shared grid.
- Added GNOME Remote Login and Desktop Sharing profiles with one connection per endpoint across Mac windows. A replacement waits for the previous helper to exit before connecting.
- Added Linux RDP mouse-selection sharing over verified SSH, with GNOME connection approval and confirmation before forwarding a middle click.
- Added a cancellable image handoff to the active draft in a nested local RUWAC terminal.
- Added PNG and clipboard-image attachment to Codex and Claude Code drafts in local and SSH RUWAC sessions.
- Integrated the Fedora 0.4.91 terminal render revision fix and labeled the Mac port 0.4.91m1.
- Added a RUWAC terminal selection for middle-click and Paste Selection, with opt-in same-user offers to the foreground window and an independent macOS clipboard.
- Added saved-layout actions for additive open, explicit restore, and opening in a new window. Live views keep their sessions and connections, and retrying a lifecycle request with the same key reuses its original result.
- Connected the bundled CLI to the Mac workspace for view and host discovery, layout events, named workspaces, and separately authorized focus and Remote Desktop controls.
- Ported resumable SFTP and recoverable staged rsync from the Fedora 0.4.87 reference. Added a direct Files tab, progress, pause and pending-job recovery.
- Added moving live terminal, Remote Desktop, and Files views or complete split tab layouts between Mac windows.
- Added drag-based window moves and restoration of detached workspace windows and their split layouts on relaunch.
- Added the Option-M Machines library with separate SSH and RDP settings, groups, search, favorites, recent connections, and Remmina import preview.
- Ported the Fedora terminal engine to macOS for persistent local and SSH terminals and added opt-in remote Codex, Claude Code, and Kimi installers.
- Added nested split views, named workspaces and window restoration for persistent terminal and remote connection tabs.
- Added embedded Remote Desktop with endpoint certificate review, Keychain credentials, dynamic sizing, five clipboard policies, and GNOME sign-in assistance.
- Added Keychain support for SSH identity passphrases and per-endpoint passwords, plus SSH uploads, guarded text editing, renaming, and empty folder creation and removal.
