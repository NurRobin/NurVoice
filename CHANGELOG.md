# Changelog

All notable changes to NurVoice. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), versions follow [Semantic Versioning](https://semver.org/).

## [0.2.0] (unreleased)

### Added

- **Desktop**: `vocabulary = ["Name", ...]` in `config.toml` lists names and terms Whisper should know while it listens. It helps where the replacement table cannot, because a misheard name comes out differently each time. Jobs of guests do not get the list, and the diagnostics bundle leaves it out.
- **Server**: `nurvoice-server` comes out of the CI. A lean build without the worker role (router, cache, collection; no recognition library, no libopus) as `nurvoice-server_*_amd64.deb` and `_arm64.deb` with the systemd unit and an example `server.toml`, plus `nurvoice-cli_*.deb` with `nurvoicectl` (the desktop package provides it itself). The Debian packages carry the revision `-1` from now on (`nurvoice_0.2.0-1_amd64.deb`); a desktop package without it does not provide `nurvoice-cli`, and apt asks to upgrade it before it installs the server. It runs on Debian 12 and newer, Ubuntu 22.04 and newer and Raspberry Pi OS. The container images come as `docker save` tarballs: lean for amd64 and arm64, full with the CPU worker for amd64 and, in releases, a full one for CPUs without AVX2 (`CPU_BASELINE=ivybridge`). The rolling release dev and every release draft carry them.
- **Desktop**: the settings page "devices" shows all your own devices in one list, servers without a screen included: what each one does, whether it is online or when it last was, and whether it shares new recordings and receives shared ones. Every device has a page with its rules and its removal; guests have a section of their own. A failed sync says with whom. A recording shows whether it is shared; its sheet and the context menu of the list change that for recordings made on this computer.
- **Server**: `own = true` in a `[[router.nodes]]` entry names a machine of your own. Only such machines and the server itself get recordings a phone keeps to itself. PCs paired with `join` get what the phone shares, as before.

- **iOS**: the devices page shows all your own devices in one list: PCs, iPhones, iPads and servers with what they do, whether they are online, and whether they share and receive. A device's page changes both rules (another device can only be restricted), and removes it from the swarm after a question. The cloud is a row of the same list. Every recording shows whether it is shared or only on this device. A removed device can take a new identity and join again.
- **iOS**: the app runs on the iPad in full size, with the list of devices and the chosen one side by side in landscape.

- **Linux**: the screen neither dims nor locks and the computer does not go to sleep while NurVoice records, also hands-free. The desktop lists NurVoice for that time. After ten minutes without a sound, or four hours, a recording no longer keeps the computer awake; the recording itself goes on.

### Removed

- **Breaking, Linux**: the D-Bus interface of the service (`dbus = true`, `org.nurrobin.NurVoice1`) is gone. It reached further than the local socket and was off by default. Scripts use `nurvoicectl`, which offers every call. An old `dbus` line in `config.toml` is ignored and logged.

### Fixed

- **Desktop**: a click on a notification opens the recording it is about, in the window that is open or in a new one, and the notification goes away. "Transcript ready" takes the place of the notice that the memo waits for the graphics card, and a notice also goes when its recording is opened or deleted. Notices about memos and conversations stay until then. On Windows a click opens the recording too; replacing works on Linux only.
- **Linux**: an app started from the tray symbol ends when the session asks it to.
- **Linux**: a conversation no longer takes the service down when PipeWire cannot find the microphone or the output of the other side, or when one of them is unplugged while it records. The microphone goes on without echo cancellation, and one that comes back is picked up again, with silence for the time it was away. `mic = "<output>.monitor"` in `config.toml` records what that output plays.
- **Linux**: stopping the service no longer waits five seconds for `wl-copy`, and the last text can still be pasted after a restart.

### Changed

- **Linux**: zbus 5.19.1 and 6.9.0 (RUSTSEC-2026-0724). A single D-Bus message with an unknown header field could cut the service or the app off from the bus, which carries the tray symbol.
- **Desktop**: the node API no longer opens the plain-HTTP port on loopback (7472) when it is switched on; this machine's own tools use the local socket. A `config.toml` that names the port in `[node] bind` keeps it. (Breaking for anything that talked to `127.0.0.1:7472` without naming it in the config.)
- **Desktop**: `config.toml` is read strictly. An unknown key (a typo), a wrong value or a bad shortcut or node address is an error instead of being skipped silently. The service keeps a private, checksummed snapshot next to each file. If the file is invalid at startup, or missing on an existing installation, the service uses that snapshot in restricted mode. Without an intact snapshot only manual recording is available. Neither fallback deletes recordings, syncs, runs AI notes, writes to the note folder or clipboard, or pastes into other windows. Recordings made during fallback stay local even after a crash and recovery. Pending recordings wait for a normal start before recovery. Only the service creates the initial configuration. To restore defaults, confirm Reset on the service page when the file is missing or invalid, or run `nurvoicectl config reset`. The settings and `nurvoicectl status` show restricted mode separately from file errors and pending service changes. Restart with a valid file to leave restricted mode. The app checks the same rules before saving and merges edits field by field, reporting conflicts. Settings of removed features (`dbus`, `[[node.wake_on_lan]]`) are still accepted and ignored.
- **Desktop and server**: with `gpu_wait = "idle"`, NurVoice no longer mistakes its own work on the graphics card for load of other programs. The next recording after a job or dictation used to wait up to a minute on an otherwise idle card. Load of other programs still makes it wait.
- **Server**: a job is never handed back to the PC that sent it. A server that had become busy could give it back while that PC was waiting for the answer, and both waited for minutes. The server now takes another machine or says at once that there is none, and the PC does the job itself; the PC also turns down its own job from a server that cannot tell who sent it.
- **License**: changed from GPL-3.0-or-later to AGPL-3.0-or-later; contributions now require the [CLA](CLA.md). Version 0.1.1 is the last version under GPL-3.0-or-later and remains available under it.

## [0.1.1] - 2026-12-12

The last version under GPL-3.0-or-later; later versions move to AGPL-3.0-or-later.

### Added

- **Desktop**: phone recordings and long memos are transcribed right away when the graphics card has been idle for a while. Games and other heavy GPU work are left alone. On a headless server, `gpu_wait = "never"` skips the waiting altogether.
- **Desktop**: `nurvoicectl transcribe FILE` transcribes an audio file through the running service.
- **Desktop**: `nurvoicectl timeline ID` shows what happened to one recording and when, and the log carries the same lines, which makes it easier to find out where a recording got stuck.
- **Linux**: meeting recording can be started, stopped and queried over D-Bus.
- **Server**: testers. A worker can take guests who each get a token of their own: `nurvoice-server tester add <name>` prints the pairing ticket once (link, code, QR picture) and stores only the token's hash, `tester revoke <name>` takes one tester out without touching anyone else, and the running server takes both over without a restart. Clients can be given limits (jobs at once, upload size, minutes of audio per day) and a short retention for their finished jobs; testers always have them. `deploy/review` has the script and the operator's steps.
- **iPhone**: push registrations with NurVoice Connect are checked with App Attest. The display shows the stages of a recording, and the device has a more analog look.

### Changed

- **Linux**: dependencies updated, among them the D-Bus library (zbus 6).
- **Desktop**: tests now cover the LED echo of the keyboard shortcuts.

### Fixed

- **Desktop**: long Parakeet recordings no longer lose sentences; they are split at pauses in speech.
- **Windows**: audio capture reconnects after the device changes or drops out.
- **Desktop**: a long dictation is transcribed once; the queue no longer picked it up a second time in the moment between pasting the text and storing it, which cost a whole second transcription and left a second version.
- **Desktop**: the speech model stays loaded while a dictation is held longer than the idle time (two minutes), instead of being unloaded and loaded again on release.
- **Windows and Linux**: the log names the graphics card Whisper uses through Vulkan, and the ones it leaves out.
- **Desktop**: logging out, shutting down or restarting the compositor no longer leaves a crash report of the app behind; it quits quietly when the window system goes away under it.
- **iPhone**: the jog wheel has finer steps for recordings under 30 seconds, and the level bars of the spiral stay inside the rim.

### Security

- Downloads through the bridge are streamed and limited in size.
- Releases are built from the commit of the release event, not from whatever a tag points to later.
- Several dependencies were updated because of published advisories, among them curve25519-dalek (RUSTSEC-2026-0620).

## [0.1.0] - 2026-11-28

The first public version. Linux is the supported platform, Windows is experimental, and the iPhone app is built from source for now.

### Added

#### Desktop

- **Dictation**: hold Ctrl+Super+Space, speak, let go; the text is pasted into the focused window and copied to the clipboard.
- **Memos**: tap the shortcut twice to start a longer recording, press once more to stop.
- **Meetings** (Ctrl+Alt+Super+Space): microphone plus the sound of the whole desktop or of one app, as two tracks; names per side, echo cancellation without headphones, and an optional speaker separation that tells up to four voices on the other side apart and lets you name them afterwards.
- **Local transcription** with Whisper (whisper.cpp) or ONNX models (Parakeet, Canary, Cohere Transcribe) in a separate process; a CPU build for every machine, a CUDA build for NVIDIA cards, Vulkan for AMD and Intel after a self-test.
- **Model catalog** in the app: download with progress, checksum, resume and delete; every card shows size, graphics memory, languages, license and maker. Without a speech model the app shows NO SPEECH MODEL, and a dictation brings a notice that points to the models page.
- **Archive** of all recordings with transcripts, several versions per recording, tags, free notes with quotes, playback and export.
- **Note folder**: memos and meetings as Markdown files with their audio, readable as an Obsidian vault; edits to tags and text come back into the archive.
- **AI titles and summaries**, off by default, with a provider of your choice (cloud or local) and the key in the system keyring.
- **My data**: storage places and sizes, what leaves the computer, deleting one recording, its audio only or everything, retention of dictation audio (30 days for new installations), export, a diagnostics bundle and crash reports that are never sent by themselves.
- **Feedback** from the settings: a report or an idea, typed or spoken, goes out through your own mail program, with a diagnostics bundle if you want.
- **Tray icon** while the service runs (Windows notification area, KDE Plasma and other StatusNotifierItem hosts on Linux): loading, ready, recording, paused or error at a glance; a double click opens the app, the menu pauses dictation, opens the note folder or quits the service. It can be switched off under display.
- **Updates in the app**, off by default; the setup assistant asks once. Channels stable, beta and dev, a notice or an automatic install while idle, each file checked against a signature. AppImage and Windows only; installations from a package never update themselves.
- **Setup assistant**: interface language, microphone, a model suggested for the graphics card, keyboard access with one click (polkit), shortcuts and a first test.
- **Interface** in English and German.
- **Licenses page**: NurVoice's license, every speech model with license and attribution, fonts and the libraries compiled into the programs; `THIRD-PARTY-LICENSES.md` with the full texts in every package.
- **Packages**: .deb, Arch package and PKGBUILD, AppImage, and for Windows a setup and a zip (experimental); `nurvoiced`, `nurvoicectl` and `nurvoice-ui` answer `--version`.

#### Devices and the network

- **Devices page** in the settings: lets devices connect, creates a pairing code as a QR code with its time left, lists paired devices with when they were last seen, unpairs them, and shows how the connections stand, including the next try of a connection that failed. `nurvoicectl pair NAME` does the same from a terminal.
- **Pairing**: the QR code carries a one-time code (once, 10 minutes); the device trades it for its own token and pins the PC's certificate. `nurvoicectl pair NAME foreign` pairs someone else's client that may only transcribe.
- **Ways to the PC**: directly in the home network, over an address you configure (a VPN, for example), or end-to-end encrypted over iroh through a relay. The phone tries every address the PC announces side by side and remembers the one that answered per Wi-Fi network.
- **Archive sync** between all paired devices, PCs and phones, in both directions.
- **Done notices**: when a job is finished the node tells the phone by push, and other systems by webhook or ntfy, without the transcript text.
- **Headless server** (`nurvoice-server`): the same node API on a machine without a desktop, with the roles worker, router (one address for all clients, each job goes to the node that is free, and to the next one if a node fails), cache and collection. Docker and systemd files in `deploy/server`.
- **NurVoice Connect** (`nurvoice-connect`, optional, self-hosted): push wake-ups without content, an iroh relay, and an encrypted bridge so the phone can upload in the background; it has no accounts and only ever sees ciphertext. Docker files and a VPS setup in `deploy/connect`.

#### iPhone (build it yourself, see `apps/ios/README.md`)

- **Record anywhere, transcribed on your own PC or server**; the transcript comes back to the phone. Recordings survive the app being killed.
- **Modes**: solo (hold the button for a snippet, tap it for a long note) and conversation.
- **Push notification** when a transcript is ready, through NurVoice Connect; the phone fills in the recording's title itself.
- **Queue feedback**: every waiting recording says why it waits (no Wi-Fi, PC not reachable, retry at a given time) and offers the one thing that helps.
- **Preview transcript** on the phone (Apple's speech recognition) until the PC's transcript arrives.
- **Collection**: the whole archive with search, transcripts, summaries and a player that streams or fetches the audio from the PC.
- **Share** voice messages, voice memos, audio and video files into the app to have them transcribed.
- **Apple Watch app**: records on the wrist, hands the recording to the phone, and works as a remote for the phone.
- **Widgets, Live Activity, Control Center and Shortcuts**.
- **The phone as a microphone for the PC**: a wireless microphone whose text lands in the PC's clipboard, or the second microphone of a meeting the PC records.
- **Interface** in German.

### Security

- Nothing runs as root. Setting up keyboard access runs a helper once through `pkexec`, and that helper is built into the program, never a file from the home folder.
- The service lets go of the keyboards while the session is locked or in the background. Members of the group `nurvoice` can read all keyboards, so on a shared computer treat membership like administrator rights.
- Data and settings folders are closed to other users (0700). API keys sit in the system keyring, phone secrets in the iPhone Keychain.
- The node API and the session bus interface are off by default. Paired devices get their own tokens, stored as hashes; listeners and pairing attempts are limited per address; unpairing takes effect at once.
- Away from home, traffic is end-to-end encrypted. A relay or a Connect gateway sees addresses, sizes and timing, never content, and only the owner of a bridge mailbox can read or delete in it.
- Speech models are checked by checksum. Updates are installed only with a valid minisign signature of the release key.
- Text written by an AI or taken from a transcript goes into the note folder in a form that cannot act: no images, links, HTML or code blocks. The presets for Claude Code and Codex start them without tools, in a folder that is emptied before every run. If you write your own Claude Code command, add `--setting-sources user`.
- Notifications show only the start of a text; diagnostics bundles carry no audio, transcripts, names of people or credentials.
- What every program can reach, and the known weak spots: [docs/security.md](docs/security.md).

### Known limits

- Windows is experimental. It runs on the maintainer's laptop with transcription on the processor; the Vulkan build for graphics cards has not been tried on real hardware yet. The programs are not signed, so SmartScreen warns at the first start.
- The iPhone app has to be built from source; there is no public TestFlight or App Store version yet. Its interface is German only. Push through NurVoice Connect works only when the gateway holds the APNs key of the app build. CarPlay stays inactive until Apple grants the entitlement.
- GNOME and X11 sessions are checked automatically (headless Weston with XWayland, Xvfb), not by hand.
- macOS and Android are not supported.
- The Linux packages need glibc 2.39 or newer (Ubuntu 24.04, Debian 13, current Arch and Fedora).

[0.2.0]: https://github.com/NurRobin/NurVoice/compare/v0.1.1...HEAD
[0.1.1]: https://github.com/NurRobin/NurVoice/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/NurRobin/NurVoice/releases/tag/v0.1.0
