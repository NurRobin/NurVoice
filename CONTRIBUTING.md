# Contributing

Thanks for helping. Bug reports, translations, testing on other desktops and code are all welcome.

## Reporting a problem

- From the app: **settings → report** sends a report, typed or spoken, with an optional diagnostics bundle (no audio, no transcripts, no keys).
- On GitHub: open an issue with the bug template. Attach the diagnostics bundle from the settings page "my data" if you can.
- Security problems: see [SECURITY.md](SECURITY.md), not the issue tracker.

## Building

See [Building from source](README.md#building-from-source) for the packages. In short:

```sh
cargo build --workspace
cargo test --workspace --exclude nurvoice-asr
cargo test -p nurvoice-asr --no-default-features --features onnx   # without CUDA
cargo clippy --workspace --exclude nurvoice-asr -- -D warnings
```

`scripts/install.sh` and `scripts/install-ui.sh` install a build into `~/.local` for daily use; `scripts/uninstall.sh` removes it.

## Layout

| Crate | What it does |
|---|---|
| `nurvoice-base` | platform-neutral core: keys and the chord state machine, DSP, paths, IPC types, translations. Pure Rust, no OS API, so it type-checks for every target from Linux |
| `nurvoice-decode` | shared audio decoder for desktop and server workers: bounded 16 kHz mono output |
| `nurvoice-platform` | OS backends behind the traits of `nurvoice-base`: keyboard grab and paste, audio, overlay, tray, clipboard (Linux, Windows; macOS not written yet) |
| `nurvoice-config` | desktop settings, defaults and strict validation shared by the app and service |
| `nurvoiced` | the service: shortcuts, recording, queue, archive (SQLite + Opus), notes folder, AI summaries |
| `nurvoice-asr` | the transcription child (whisper.cpp, ONNX Runtime) |
| `nurvoice-diar` | speaker separation for meetings |
| `nurvoice-models` | model catalog, downloads, update lookup and verification |
| `nurvoice-ai` | AI providers (OpenAI-compatible, Anthropic, a local program) |
| `nurvoice-ipc` | the local socket / named pipe |
| `nurvoice-ui` | the app (Slint) |
| `nurvoice-proto` | the wire contract: node API, sync ops, pairing tickets, NurVoice Connect messages |
| `nurvoice-sync` | replica sync: op log, version vectors, merged state per recording |
| `nurvoice-net` | transport: LAN, URL and iroh routes, pinned TLS, Bonjour discovery, route choice |
| `nurvoice-node` | the node API as a library: transcription jobs, health, sync, blobs, notifications |
| `nurvoice-bridge` | end-to-end encryption of the objects in the Connect bridge |
| `nurvoice-connect` | NurVoice Connect: push gateway, iroh relay, bridge mailboxes |
| `nurvoice-server` | the headless server: worker, router, swarm cache and collection roles |
| `nurvoice-mobile` | the Rust core of the iOS app (archive, sync, upload queue, pairing), exported through UniFFI |

## Tests

`cargo test` covers the logic. The scripts in `tests/` drive the real programs and never touch your desktop: a nested, invisible KWin for the clipboard and the app, a private D-Bus session, virtual test keyboards that a udev rule hides from the compositor, a null sink fed with the synthetic voice set in `tests/voice` instead of a microphone, and a temporary data folder.

| Script | Checks |
|---|---|
| `tests/e2e-daemon.sh` | dictation into the clipboard, memo, queue, re-transcription, unloading, release of the keyboard after a crash |
| `tests/e2e-meeting.sh` | meeting recording from an app, speaker names, echo |
| `tests/idle-measure.sh`, `tests/idle-ui.sh` | wakeups, CPU and memory while idle |
| `tests/licenses-ui.sh` | screenshots of the model cards, the licenses page and the main window |
| `tests/ui-pages.sh` | screenshots of every page, settings page and assistant step in English and German, at the app's own and its smallest size |
| `tests/ui-swarm.sh` | the devices page and the sharing of recordings against a service that knows a whole swarm: screenshots of every state, and what the app asks for when it is used with the keyboard |
| `tests/first-start.sh` | first start without a model, without keyboard access and without NVIDIA: daemon status, choice of the transcription build, screenshots |
| `tests/e2e-onnx.sh`, `tests/e2e-gpu-idle.sh`, `tests/e2e-spool.sh` | ONNX models, a long note waiting for an idle GPU, recordings surviving a kill |
| `tests/config-strict.sh` | a typo in `config.toml` shows up in `nurvoicectl status` while the service runs on; a wrong file at start restricts both the last good copy and the defaults; no loopback port for the node API by default |
| `tests/e2e-dictation-once.sh` | a dictation is transcribed once and keeps its model while held |
| `tests/e2e-tray.sh`, `tests/pill-check.sh`, `tests/ui-start.sh`, `tests/ui-playback.sh` | tray icon, recording pill, app start and playback |
| `tests/update-check.sh`, `tests/appimage-update.sh` | update lookup and the self-replacing AppImage |
| `tests/windows-setup.sh`, `tests/windows-update.sh` | the Windows setup and its update under Wine |

The other scripts are measurements (latency, list scaling, level rate, renderer comparison); each says in its header what it does.

They need `cargo build --release` and run on Linux with KWin, PipeWire and `spectacle`. GPU tests take `flock /tmp/ml-heavy.lock` so two of them never share the graphics card.

## Conventions

- Code, comments and commit messages in English. Comments say why, not what; no notes about how the code came to be.
- Commit messages: `type(scope): what changed`, e.g. `fix(ui): …`, `feat(daemon): …`, `ci: …`.
- Interface texts are English in the source (`@tr("…")` in Slint, `tr("…")` in Rust); add the German text to the `.po` files. `cargo test` fails on missing or unused translations.
- `scripts/check-private.sh` runs in CI and refuses home-network addresses, personal paths and tracker keys. Use the neutral names of the tests (Alex, Sam, Mia), `*.example` domains and `192.0.2.0/24`.
- A new dependency needs a license that `deny.toml` allows; run `scripts/licenses.sh` afterwards to update `THIRD-PARTY-LICENSES.md`.
- Every pull request runs `linux.yml` (tests, clippy, packages, licenses); changes to code or the Windows packaging also run `windows.yml`.

## Translating

See [Translating](README.md#translating).

## License

NurVoice is licensed under the GNU Affero General Public License, version 3 or later ([LICENSE](LICENSE)). Version 0.1.1 is the last version under the GPL, version 3 or later, and remains available under it.

## Contributor License Agreement

Every contribution must satisfy the [CLA](CLA.md). You keep the copyright in your contribution and grant the company named in the CLA the right to use it, including under other licenses later (for example commercial ones). Checking the CLA box in the pull request template records your acceptance; there is no bot that can accept it for you, and a pull request from someone else without the box checked fails the `cla` check.
