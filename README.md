<div align="center">

<img src="dist/nurvoice.svg" width="88" alt="" />

# nurvoice.

**Local speech to text for Linux, plus an iPhone app that sends to your own PC.**

**English** · [Deutsch](README.de.md)

[![Release](https://img.shields.io/github/v/release/NurRobin/NurVoice?style=flat-square&color=121212&label=release)](https://github.com/NurRobin/NurVoice/releases) [![License: AGPL-3.0-or-later](https://img.shields.io/badge/license-AGPL--3.0--or--later-121212?style=flat-square)](LICENSE) [![Linux](https://img.shields.io/badge/linux-KDE%20%C2%B7%20GNOME%20%C2%B7%20Wayland%20%C2%B7%20X11-121212?style=flat-square)](#install) [![Windows](https://img.shields.io/badge/windows-experimental-ff5500?style=flat-square)](#install) [![iPhone](https://img.shields.io/badge/iphone-build%20it%20yourself-121212?style=flat-square)](#iphone)

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/media/hero-dark.webp" />
  <img src="docs/media/hero-light.webp" width="880" alt="Holding Ctrl+Meta+Space: a small pill shows the microphone level, then three dots, then PASTED, and the sentence appears in the text field. Then an iPhone records a note, it travels to the PC and opens there as a transcript with an AI summary." />
</picture>

[Download](https://github.com/NurRobin/NurVoice/releases/latest) · [Install](#install) · [iPhone](#iphone) · [Self-hosting](#self-hosting) · [Privacy](#what-leaves-your-computer) · [Security](docs/security.md) · [Changelog](CHANGELOG.md)

</div>

## Why

- Transcribes on your own computer
- Works in any app, Wayland and X11
- Keeps every recording, searchable
- iPhone records, your PC transcribes
- No account, no telemetry, AGPL

## How it works

1. **Hold** <kbd>Ctrl</kbd> + <kbd>Super</kbd> + <kbd>Space</kbd>
2. **Speak**
3. **Let go**
4. **Done:** the text is pasted and on the clipboard

## Features

**Dictation and memos.** Hold to dictate, tap twice for a memo.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/media/dictate-dark.webp" />
  <img src="docs/media/dictate-light.webp" width="880" alt="The recording pill: level bars while holding the shortcut, walking dots while transcribing, PASTED, then a memo with a running clock." />
</picture>

**Archive.** Every recording with transcript, versions and tags. AI summaries if you want them.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/media/archive-dark.webp" />
  <img src="docs/media/archive-light.webp" width="880" alt="The archive: a list of recordings, a memo with its AI summary and tasks, its transcript, then a conversation with speaker names." />
</picture>

<table>
<tr>
<td width="50%" valign="top"><b>Meetings.</b> Microphone plus desktop or one app, with speaker names.</td>
<td width="50%" valign="top"><b>Models.</b> Whisper, Parakeet, Canary, Cohere. CPU, CUDA or Vulkan.</td>
</tr>
<tr>
<td width="50%">
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/media/meeting-dark.webp" />
  <img src="docs/media/meeting-light.webp" alt="A conversation transcript with the speakers Alex and Jordan and timestamps." />
</picture>
</td>
<td width="50%">
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/media/models-dark.webp" />
  <img src="docs/media/models-light.webp" alt="The models page in the settings: model cards with size, graphics memory, languages, license and maker." />
</picture>
</td>
</tr>
</table>

Also in the box: memos and meetings as Markdown in a note folder that Obsidian can open, a tray icon, a setup assistant, a page that shows what is stored where and deletes it, and feedback from inside the app. The desktop app speaks English and German.

## iPhone

**Record anywhere, your PC transcribes.** At home over your own network, away end-to-end encrypted.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/media/phone-dark.webp" />
  <img src="docs/media/phone-light.webp" width="880" alt="The iPhone app: first start, comparing the pairing code, the record screen, a recording at 4:35, and the collection with the recordings on their way to the PC." />
</picture>

- Hold the button for a snippet, tap it for a long note, or record a conversation
- A push tells you when the transcript is ready
- Apple Watch app, widgets, Live Activity, Control Center and Shortcuts
- The queue says why a recording waits and when it tries again
- The phone can also be a wireless microphone for the PC

Not in the App Store yet: build it yourself ([apps/ios](apps/ios/README.md)), a public TestFlight beta is planned. The app is in English and German, following the system language.

<details>
<summary><b>Pair the phone with your PC</b></summary>

1. In the desktop app, open **settings → devices** and switch on "devices may connect".
2. Type a name for the phone and create a code. A QR code appears; it works once and for 10 minutes.
3. Scan it with the iPhone app and follow the steps there.

From a terminal, `nurvoicectl pair iphone` prints the same QR code.

At home the phone finds the PC by itself. Away from home it uses an address you configure (a VPN, for example) or an end-to-end encrypted [iroh](https://www.iroh.computer/) connection through a relay, which you switch on in `~/.config/nurvoice/config.toml`:

```toml
[node]
enabled = true
iroh = true      # reachable away from home through a relay
```

Push notices and background uploads go through [NurVoice Connect](#self-hosting), which only ever sees ciphertext. Details in [docs/security.md](docs/security.md).

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/media/iphone-dark.webp" />
  <img src="docs/media/iphone-light.webp" width="880" alt="Four iPhone screens: comparing the pairing code, the record screen, a long note recording at 4:34, and the collection with uploads and transcripts." />
</picture>

</details>

## Self-hosting

Everything the phone talks to can run on your own machines. Both parts are optional.

- **Headless server** (`nurvoice-server`): the PC's transcription service for a machine without a desktop, such as a home server or a container. Choose a profile in `server.toml`: `gateway` only forwards jobs, `gpu` transcribes and can also route, `home` adds a cache or an archive, and `cloud` accepts Connect grants. With `[processor]`, audio goes to an external service and `/health` reports `external_processor: true`. Docker and systemd files: [deploy/server](deploy/server). The releases carry a lean `.deb` (router and cache, x86-64 and arm64) and the container images (`docker load < FILE`). An archive that a newer build migrated is refused by an older build from this version on; rolling back to an older build: [deploy/review/README.md](deploy/review/README.md#rolling-back-to-an-older-build).
- **NurVoice Connect** (`nurvoice-connect`): push wake-ups without content, an iroh relay, and an encrypted mailbox so the phone can upload in the background. It has no accounts and cannot read what it stores. Docker files and a VPS setup: [deploy/connect](deploy/connect).

**Pair your own devices:** On `gateway`, `gpu` and `home` servers with a local Unix socket, HTTPS and a reachable address, `nurvoicectl --server pair NAME` issues a device code. Only give it to a device you own: it can exchange the device list and, on `home`, access the shared archive or cache. On a phone, confirm the server is yours after scanning. On a PC use `nurvoicectl pair-peer TICKET`. With a verified HTTPS pairing, the PC saves the destination and connects after a restart. If pairing fails halfway, run the same command with the same ticket again. Use `--client` for transcription-only clients. A gateway's outbound `join` also remains a client connection, not membership in the PC's device list. A recording you keep on the phone only goes through a gateway to a PC that is paired with it as your own device. If the PC is only joined, the recording waits until the phone reaches the PC itself.

**Pair a removed device again:** On the removed PC run `nurvoicectl renew-device --yes`, or `nurvoicectl --server renew-device --yes` on a server. Restart the service and pair with a fresh code. This replaces the device ID and key. You need to pair your devices again. The archive stays intact and the old identity remains revoked.

Keep your old `server.toml` when switching from `roles` to `profile`. Older binaries reject `profile`. Before rolling back, run the older binary with `--config server.toml --check` on the saved file.

What each of them can see: [docs/security.md](docs/security.md). NurVoice is under the AGPL: whoever offers a modified NurVoice to others over a network must offer them its source.

### A gateway on a Raspberry Pi

A small always-on machine that hands jobs to your PC, so phones and scripts have one address. It needs a 64-bit system; the server package needs a `systemd` and a glibc of Debian 12 (Raspberry Pi OS bookworm) or newer, or Ubuntu 22.04 or newer. The commands `join` and `pair --client` come with the release that follows 0.1.1.

1. **64-bit?** `uname -m` prints `aarch64` and `dpkg --print-architecture` prints `arm64`. A 32-bit system (`armhf`) is not supported.
2. **Download** `nurvoice-server_*_arm64.deb`, `nurvoice-cli_*_arm64.deb`, `SHA256SUMS` and `SHA256SUMS.minisig` from the [releases page](https://github.com/NurRobin/NurVoice/releases) into one folder (x86-64 machines: the `amd64` files).
3. **Check them** (see "Check a download" below):
   ```sh
   minisign -Vm SHA256SUMS -P RWTkuSPKXSlaPw37KJ+/4nPYzOm3Sutv0AkxWaa+CvGiv4C6ZtebiT+j
   sha256sum -c --ignore-missing SHA256SUMS
   ```
4. **Install both packages in one command:** `sudo apt install ./nurvoice-server_*_arm64.deb ./nurvoice-cli_*_arm64.deb`. `nurvoice-cli` is `nurvoicectl`. On a computer that has the desktop package of this release (`0.2.0-1` or newer) install only `nurvoice-server`, it accepts the desktop package instead of `nurvoice-cli`; later server updates do not touch the desktop package. An older desktop package (0.1.1, or the 0.2.0 without the `-1`) has to be upgraded first, otherwise apt offers to remove it.
5. **Configure.** `init gateway` creates a new `server.toml` with `profile = "gateway"`. For LAN clients, uncomment `https` and `public_urls` and set the Raspberry Pi's address there. Otherwise only the local socket is active.
   ```sh
   nurvoice-server init gateway
   editor server.toml
   nurvoice-server --config server.toml --check
   sudo install -m640 server.toml /etc/nurvoice-server/server.toml
   ```
   `install -m640` gives the `nurvoice-config` group read access. The service cannot read the private file written by `init` directly. The package ships the templates in `/usr/share/nurvoice-server/`. If you also need a sync cache, use `server.example.toml` there instead of `server.gateway.example.toml`. This router and cache combination still uses `roles`.
6. **Start:** `sudo systemctl enable --now nurvoice-server`. Check it with `sudo curl --unix-socket /run/nurvoice-server/server.sock http://localhost/health`. The service owns the socket, so the CLI needs `sudo` here. Package upgrades restart a running service.
7. **On the PC** (with the node API on): `nurvoicectl pair gateway foreign` prints a pairing code (and a QR code) that works once.
8. **On the gateway:** `sudo nurvoicectl join -` and paste the code (finish with Ctrl-D); `sudo nurvoicectl join` without an argument asks for it hidden. The PC is remembered in the server's data directory, no entry in `server.toml`. With LAN access enabled: `sudo nurvoicectl pair phone --client`.
9. **Try it:** `sudo nurvoicectl transcribe message.m4a` on the gateway sends the file through the router to the PC and prints the text.

The same lean server is the container image `nurvoice-server-lean_*_arm64.tar.gz` (`_amd64` on x86-64). Place [docker-compose.lean.yml](deploy/server/docker-compose.lean.yml) and the image file in an empty directory and run the commands there. The regular `docker-compose.yml` builds the full image from source.

```sh
docker load < nurvoice-server-lean_*_arm64.tar.gz
docker run --rm --entrypoint cat nurvoice-server:lean /etc/nurvoice-server/server.gateway.example.toml >server.toml
editor server.toml    # for LAN access: https and public_urls as in step 5
sudo chown 10001:10001 server.toml && sudo chmod 600 server.toml    # the container's user reads it
docker compose -f docker-compose.lean.yml up -d
docker compose -f docker-compose.lean.yml exec server nurvoicectl join -   # then the PC's code, as in step 8
```

Compose runs `nurvoice-server:lean` read-only, without capabilities, with the gateway example and a private tmpfs for the socket of `nurvoicectl` (`/run/nurvoice-server`, closed to everyone but the container's user). The same as a single command: `docker run -d --name nurvoice-server --read-only --cap-drop ALL --tmpfs /run/nurvoice-server:uid=10001,gid=10001,mode=0700 -v nurvoice-server-data:/var/lib/nurvoice-server -v "$PWD/server.toml:/etc/nurvoice-server/server.toml:ro" -p 7473:7473 nurvoice-server:lean`. Step 7 on the PC stays the same. On the gateway use `docker exec -it nurvoice-server nurvoicectl ...`. The images with a speech worker are `nurvoice-server-full_*_amd64.tar.gz` (and `-full-compat` for processors with AVX and F16C but without AVX2, FMA or BMI2, such as Ivy Bridge; slower).

## Install

Packages are on the [releases page](https://github.com/NurRobin/NurVoice/releases).

| Platform | Package | Status |
|---|---|---|
| Debian, Ubuntu | `nurvoice_*_amd64.deb` | used daily (KDE Plasma, Wayland) |
| Arch Linux | `nurvoice-*.pkg.tar.zst` or `PKGBUILD` | used daily |
| Other Linux | `NurVoice-*-x86_64.AppImage` | used daily |
| GNOME, X11 sessions | any of the above | automated tests only |
| Windows 10/11 | `NurVoice-*-experimental-Setup.exe` or `NurVoice-*-windows-x64-experimental.zip` | experimental: runs on the maintainer's laptop (transcription on the processor); the Vulkan GPU build has not been tried on real hardware yet |
| iPhone | build it yourself | first version, public TestFlight planned |
| macOS | | not supported |

Linux: x86-64, glibc 2.39+ (Ubuntu 24.04, Debian 13, current Arch/Fedora), PipeWire, systemd. No graphics card needed.

<details>
<summary><b>Install commands</b></summary>

```sh
sudo apt install ./nurvoice_*.deb                          # Debian, Ubuntu
sudo pacman -U nurvoice-*.pkg.tar.zst                      # Arch (or makepkg -si with PKGBUILD, nurvoice.install and the source archive)
chmod +x NurVoice-*.AppImage && ./NurVoice-*.AppImage install   # AppImage
```

**Keyboard access (Linux).** The shortcuts read `/dev/input`, pasting uses `/dev/uinput`. The packages grant both to the group `nurvoice`:

```sh
sudo usermod -aG nurvoice "$USER"          # then log in again
systemctl --user enable --now nurvoiced
```

Key presses are passed on and never stored; the service lets go of the keyboards while the screen is locked. On a shared computer, members of the group can read what others type. AppImage or source build: `./NurVoice.AppImage keyboard-access | sudo bash -s -- "$USER"`, or the rule in `packaging/linux/70-nurvoice.rules`.

**Windows.** Run the setup, or unpack the zip and run `powershell -ExecutionPolicy Bypass -File .\install.ps1`. Installs for your user without administrator rights; the programs are not signed, so SmartScreen may ask once. On Windows, Super is the Windows key.

**Graphics cards.** With NVIDIA, a CUDA build runs Whisper faster (CUDA 13). The ONNX models stay on the processor unless a self-test finds the graphics card faster (needs cuDNN 9: `NURVOICE_ONNX_GPU=1 scripts/install.sh`). A model needs 0.5 to 3 GB of disk and memory.

**Queue.** With `gpu_wait = "idle"`, long memos and phone uploads wait for a quiet minute (GPU load below 50%, at least 2560 MiB free now). On Linux with NVIDIA, NurVoice keeps a rolling history in memory. When transcription uses the GPU, it reads the driver buffer every few seconds even with an empty queue. After startup or a gap, it waits only for the missing time. Windows starts measuring the selected adapter when a job arrives. Load caused by NurVoice itself does not count: after its own work, the next job only checks for one to two seconds that the card is quiet. Load from other programs before or after that work still makes jobs wait.

The default in `config.toml` is `gpu_wait = "idle"` before the first section. The server still starts immediately by default (`gpu_wait = "never"` under `[worker]`). `never` also skips the memory check. With `idle`, adjust `gpu_min_free_vram_mb` to fit your card. On Linux and Windows, background jobs run at low CPU and I/O priority, dictations at normal priority. This does not lower GPU priority on consumer NVIDIA cards.

</details>

<details>
<summary><b>Check a download</b></summary>

Every release carries `SHA256SUMS` and its minisign signature `SHA256SUMS.minisig`. In the folder with the downloads:

```sh
minisign -Vm SHA256SUMS -P RWTkuSPKXSlaPw37KJ+/4nPYzOm3Sutv0AkxWaa+CvGiv4C6ZtebiT+j
sha256sum -c --ignore-missing SHA256SUMS
```

The first line checks that the list comes from the release key, the second that your files match the list. The in-app updates of the AppImage and the Windows setup run the same check before they install anything.

</details>

## First steps

Open NurVoice; the setup assistant picks the microphone and downloads a model. Without a model the app shows NO SPEECH MODEL, and a dictation only brings a notice that points to settings → models.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/media/welcome-dark.webp" />
  <img src="docs/media/welcome-light.webp" width="640" alt="The setup assistant: welcome to nurvoice, interface language, the three shortcuts as key caps." />
</picture>

| Shortcut | Does |
|---|---|
| Hold <kbd>Ctrl</kbd> + <kbd>Super</kbd> + <kbd>Space</kbd> | dictate into the focused window |
| Tap it twice | start a memo, press once more to stop |
| <kbd>Ctrl</kbd> + <kbd>Alt</kbd> + <kbd>Super</kbd> + <kbd>Space</kbd> | start or stop a meeting |

Shortcuts can be changed in the settings. Record other people only with their consent.

## Transcribe a file from a script or agent

With `nurvoiced` running and a speech model installed, use the local socket without pairing:

```sh
nurvoicectl transcribe message.opus > message.txt
nurvoicectl transcribe interview.m4a --lang en --model whisper-turbo-q8 --json --keep
```

The command accepts Ogg Opus (`.opus`, `.ogg`), M4A (AAC), MP3 and WAV. Each file must be at most 64 MiB and 20 minutes long.
It writes plain text to stdout. With `--json` you get `text`, `language` (the language setting or `auto`), `model` and `segments` (`start_ms`, `end_ms`, `text`). On failure the command writes to stderr and exits with a nonzero code.

The daemon processes one local file at a time. Dictations take priority. Longer files wait for an idle GPU at the same duration threshold as memos. `--lang` and `--model` apply only to this file.

Nothing is archived by default. `--keep` saves the audio and transcript as a memo. If AI summaries are enabled, the configured provider also receives the transcript.

### Use a gateway without a local model

`nurvoice-server init gateway` writes [server.toml](deploy/server/server.gateway.example.toml) in the current directory. Use `--out PATH` to write elsewhere. Existing files are never replaced. For LAN clients, enable `https` and `public_urls`. Install the file at `/etc/nurvoice-server/server.toml` with read access for the service and start it. On each PC with the node API enabled, run `nurvoicectl pair gateway foreign`. Then run these commands as the gateway's socket owner:

```sh
nurvoicectl join - < ticket.txt       # one NV1 code from stdin
nurvoicectl transcribe message.m4a
nurvoicectl pair automation --client   # optional: give a LAN client its own code
```

For hidden input, run `nurvoicectl join` without arguments. `join NV1...` still works, but the code can appear in the process list and shell history. Use `pair NAME foreign` on the desktop and `pair NAME --client` on the gateway, even when both services run locally.

The gateway sends audio to a paired PC at foreign priority. If that PC fails, another can take over. When `nurvoiced` is running locally, use `nurvoicectl --server transcribe message.m4a` to select the gateway. For a different socket, add its path after `--server`. `--keep` requires the desktop daemon.

## What leaves your computer

| What | When |
|---|---|
| Audio recorded on the desktop | stays local when transcribed on this PC |
| Files passed to `nurvoicectl transcribe` | When `nurvoiced` is unavailable and a gateway socket exists, or you select `--server`, the gateway sends the audio to a paired PC. |
| Phone recordings | to your own PC only, directly or end-to-end encrypted |
| Speech model download (Hugging Face) | when you pick a model |
| Transcripts of memos and meetings | only if you switch on AI summaries, to the provider you choose (local works too) |
| Push wake-ups for the phone | only with a Connect server set up; they carry no transcript text |
| Version check (GitHub) | only if you allow it; never for packages |
| Diagnostics | only as a zip you send yourself |

No account, no telemetry, no crash upload. What each program can reach: [docs/security.md](docs/security.md).

<details>
<summary><b>Rights, data folders, uninstall</b></summary>

- **Rights:** keyboard (above), microphone and computer sound only while recording, clipboard and the focused window for pasting, network only for the table above.
- **Data:** settings in `~/.config/nurvoice/config.toml`, recordings, transcripts and models in `~/.local/share/nurvoice`, log in `journalctl --user -u nurvoiced`. Windows: `%APPDATA%\NurVoice` and `%LOCALAPPDATA%\NurVoice`.
- **Reset settings:** Run `nurvoicectl config reset`, confirm the reset and restart `nurvoiced` to use the defaults, including the default audio retention period.
- **Uninstall:** `sudo apt remove nurvoice`, `sudo pacman -R nurvoice`, `./NurVoice-*.AppImage uninstall`, `scripts/uninstall.sh`, or Settings > Apps on Windows. Package managers keep your recordings; delete the folders above to remove them.

</details>

## Building from source

Needs Rust (stable), CMake, Clang, pkg-config and the development files of PipeWire, D-Bus, xkbcommon, Wayland, fontconfig and OpenSSL.

```sh
sudo apt install build-essential cmake clang libclang-dev pkg-config libssl-dev \
  libpipewire-0.3-dev libspa-0.2-dev libdbus-1-dev libxkbcommon-dev \
  libwayland-dev libfontconfig1-dev libfreetype-dev
packaging/linux/build.sh                                            # CPU build
NURVOICE_ASR_FEATURES=cuda,onnx,ort-cuda packaging/linux/build.sh   # NVIDIA build
cargo test --workspace
packaging/deb/build-deb.sh && packaging/appimage/build-appimage.sh  # target/packages
```

`scripts/install.sh` and `scripts/install-ui.sh` install into `~/.local` instead. iPhone: [apps/ios/README.md](apps/ios/README.md). Server and Connect: [`deploy/`](deploy). After a dependency change, `scripts/licenses.sh` renews `THIRD-PARTY-LICENSES.md`.

<details>
<summary><b>Translating</b></summary>

English is the source, German ships with the app. For a language `xx`, copy `crates/nurvoice-ui/lang/de/LC_MESSAGES/nurvoice-ui.po` to `lang/xx/…` and `crates/nurvoice-base/lang/de.po` to `xx.po`, translate every `msgstr` and keep placeholders like `{}` and `{name}`. Register it in `CATALOGS` and `TABLES` (`crates/nurvoice-base/src/i18n.rs`), in `OBERFLAECHE` (`crates/nurvoice-ui/src/main.rs`) and in the language row of `crates/nurvoice-ui/ui/app.slint`. `cargo test --workspace` checks the files.

</details>

## Contributing

Reports, translations, tests on other desktops (and on Windows) and code are welcome: [CONTRIBUTING.md](CONTRIBUTING.md). From the app, **settings → report** sends a report, typed or spoken. Security problems: [SECURITY.md](SECURITY.md). [Code of conduct](CODE_OF_CONDUCT.md).

## License

AGPL-3.0-or-later ([LICENSE](LICENSE)). Fonts Archivo and Doto: SIL OFL. Compiled-in libraries: [THIRD-PARTY-LICENSES.md](THIRD-PARTY-LICENSES.md).

<details>
<summary><b>Speech model licenses</b></summary>

Models are downloaded separately and keep their own licenses.

| Model | License | Made by |
|---|---|---|
| Whisper (turbo, small) | MIT | OpenAI, converted by the ggml authors |
| Silero VAD | MIT | Silero Team |
| Parakeet TDT 0.6B v3, Canary 1B v2 | CC-BY-4.0 | NVIDIA, ONNX (int8) by a third party |
| Streaming Sortformer 4spk v2 (speakers) | CC-BY-4.0 | NVIDIA, ONNX by a third party |
| Cohere Transcribe | Apache-2.0 | Cohere Labs, ONNX (int8) by a third party |

NVIDIA's cuDNN is under NVIDIA's license and not part of NurVoice.

</details>
