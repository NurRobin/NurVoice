# Changelog

All notable changes to NurVoice. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), versions follow [Semantic Versioning](https://semver.org/).

## [0.1.0] - unreleased

The first public version. Linux is the supported platform; the Windows zip is experimental and untested.

### Added

- **Dictation**: hold Ctrl+Super+Space, speak, let go; the text is pasted into the focused window and copied to the clipboard.
- **Memos**: double-tap the shortcut to start a longer recording, press once more to stop.
- **Meetings**: microphone plus the sound of the whole desktop or of one app, as two tracks; names per side, echo cancellation without headphones, an optional speaker separation that tells up to four voices on the other side apart and lets you name them afterwards.
- **Local transcription** with Whisper (whisper.cpp) or ONNX models (Parakeet, Canary, Cohere Transcribe) in a separate process; CPU build for every machine, CUDA build for NVIDIA cards, Vulkan for AMD and Intel after a self-test.
- **Model catalog** in the app: download with progress, checksum, resume and delete; every card shows size, graphics memory, languages, license and maker.
- **Archive** of all recordings with transcripts, several versions per recording, tags, free notes with quotes, playback and export.
- **Note folder**: memos and meetings as Markdown files with their audio, readable as an Obsidian vault.
- **AI summaries**, off by default, with a provider of your choice (cloud or local) and the key in the system keyring.
- **My data**: storage places and sizes, what leaves the computer, deleting one recording, its audio only or everything, retention of dictation audio (30 days for new installations), export, a diagnostics bundle and crash reports that are never sent by themselves.
- **Tray symbol** while the service runs (Windows notification area, KDE Plasma and other StatusNotifierItem hosts on Linux): loading, ready, recording, paused or error at a glance; double click opens the app, the menu pauses dictation, opens the note folder or quits the service. Can be switched off under display.
- **Update notice**, off by default; the setup assistant asks once. Never for installations from a package.
- **Setup assistant**: microphone, a model suggested for the graphics card, keyboard access with one click (polkit), shortcuts and a first test.
- **Interface** in English and German.
- **Settings page "licenses"**: NurVoice's license, every speech model with license and attribution, fonts and the libraries compiled into the programs; `THIRD-PARTY-LICENSES.md` with the full texts in every package.
- **Packages**: .deb, Arch package and PKGBUILD, AppImage, Windows zip (experimental, untested); `nurvoiced`, `nurvoicectl` and `nurvoice-ui` answer `--version`.
- **iPhone app** (build it yourself, see `apps/ios/README.md`): record on the phone, transcribed on your own PC; the archive syncs both ways; playback streams or fetches the audio from the PC; share voice messages and audio files into it; widgets, Live Activity, Control Center and Shortcuts; recordings survive the app being killed.
- **Pairing**: `nurvoicectl pair NAME` shows a QR code with a one-time code (10 minutes, once); the phone trades it for its own token.
- **Away from home**: the phone reaches the PC directly in the home network, over an address you configure (e.g. a VPN), or end to end encrypted over iroh through a relay.
- **NurVoice Connect** (optional, self-hosted): push wake-ups without content, an iroh relay, and an encrypted bridge so the phone can upload in the background; the gateway only ever sees ciphertext.
- **Headless server** (`nurvoice-server`): the same node API on a machine without a desktop, as a worker or a router in front of other nodes.
- **Home network first, also in the background**: the phone tries every address the PC announces side by side, keeps the one that answered per Wi-Fi network and uses it at the next start even before Bonjour answers; "stand." names the way (heimnetz, adresse, direkt, relay, brücke) and shows a refused local network permission with a way to the settings.
- **Connect out of the box**: the pairing ticket carries the PC's Connect server, the app takes it (or the build's default) as its own, and the bridge is on by default, so uploads that find no direct way go over the bridge instead of waiting for the open app.

### Security

- Keyboard setup: the app hands `pkexec` its built-in helper and never a file in the home folder; the AppImage prints it with `keyboard-access` for `sudo bash -s`.
- The service lets go of the keyboards while the session is locked or in the background.
- Data and settings folders are closed to other users of the machine (0700).
- The node announces itself over Bonjour only on interfaces that look like a home network, not on loopback, container or VM bridges or VPN tunnels (`[node] bonjour_interfaces` and `bonjour_ignore` choose).
- Note folder: no write follows a link placed there; AI text is written so that it cannot act: no images, links, HTML or code blocks, only plain inline code.
- Requests to the service take model files only from the catalog, the model folder or the config. The session bus interface is off unless `dbus = true`.
- The presets for Claude Code and Codex as AI programs start them without tools.
- Updates and release lists only over https; an AppImage variable inherited from another program is not taken for the own file.
- Notifications show the start of a text, not all of it; diagnostics bundles carry no names of people and no credentials from URLs.
- AI program: it starts in a folder of its own that is emptied before every run, not in the shared temp folder, and the Claude Code preset loads the user's settings only. Add `--setting-sources user` to a Claude command you configured yourself.
- Connect bridge: only the owner of a mailbox can list, read and delete in it, and a stored object is never replaced. Update nodes and apps before the gateway, or set `[bridge] open_mailboxes = true` on the gateway until they are.
- Bridge worker: an upload it cannot finish no longer holds its place, and a job whose result was stored does not run again when its upload comes back.
- Pairing on the phone: a code cannot swap the keys of a PC that is paired already; a code from a link is marked and must carry a one-time code.
- Node: limits per address on the listeners and on pairing attempts; an unpaired device gets nothing from a sync answer that was held back; unpairing also drops its push targets and jobs.
- Note folder: the transcript and bare addresses are written so that they cannot act either; a note deleted from the folder is not brought back by a file that only names its id; note files are read without following links.
- iPhone: bridge reply key, push handle and push token in the Keychain; the shared folders are excluded from backups.
- Headless server: its Unix socket is `0600`, whatever the umask.
- See [docs/security.md](docs/security.md) for what the programs can reach and the known weak spots.

### Known limits

- Windows has never run on a real machine; the zip is built and type-checked only.
- GNOME and X11 sessions are checked automatically (headless Weston with XWayland, Xvfb), not by hand.
- macOS is not supported.
- The packages need glibc 2.39 or newer (Ubuntu 24.04, Debian 13, current Arch and Fedora).
