<div align="center">

<img src="dist/nurvoice.svg" width="88" alt="" />

# nurvoice.

**Lokale Spracherkennung für Linux, dazu eine iPhone-App, die an deinen eigenen PC schickt.**

[English](README.md) · **Deutsch**

[![Lizenz: GPL-3.0-or-later](https://img.shields.io/badge/lizenz-GPL--3.0--or--later-121212?style=flat-square)](LICENSE) [![Linux](https://img.shields.io/badge/linux-KDE%20%C2%B7%20GNOME%20%C2%B7%20Wayland%20%C2%B7%20X11-121212?style=flat-square)](#installieren) [![Windows](https://img.shields.io/badge/windows-experimentell-ff5500?style=flat-square)](#installieren) [![iPhone](https://img.shields.io/badge/iphone-selbst%20bauen-121212?style=flat-square)](#iphone)

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/media/hero-dark.webp" />
  <img src="docs/media/hero-light.webp" width="880" alt="Strg+Meta+Leertaste wird gehalten: eine kleine Pille zeigt den Mikrofonpegel, dann drei Punkte, dann PASTED, und der Satz erscheint im Textfeld. Danach nimmt ein iPhone eine Notiz auf, sie wandert zum PC und öffnet sich dort als Transkript mit KI-Zusammenfassung." />
</picture>

[Installieren](#installieren) · [iPhone](#iphone) · [Datenschutz](#was-deinen-rechner-verlässt) · [Sicherheit](docs/security.md) · [Changelog](CHANGELOG.md)

</div>

## Warum

- Schreibt auf deinem eigenen Rechner ab
- Geht in jeder App, Wayland und X11
- Behält jede Aufnahme, durchsuchbar
- iPhone nimmt auf, dein PC schreibt
- Kein Konto, keine Telemetrie, GPL

## So geht's

1. **Halten:** <kbd>Strg</kbd> + <kbd>Super</kbd> + <kbd>Leertaste</kbd>
2. **Sprechen**
3. **Loslassen**
4. **Fertig:** der Text ist eingefügt und in der Zwischenablage

## Funktionen

**Diktat und Notizen.** Halten zum Diktieren, zweimal tippen für eine Notiz.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/media/dictate-dark.webp" />
  <img src="docs/media/dictate-light.webp" width="880" alt="Die Aufnahme-Pille: Pegelbalken beim Halten, wandernde Punkte beim Abschreiben, PASTED, danach eine Notiz mit laufender Uhr." />
</picture>

**Archiv.** Jede Aufnahme mit Transkript, Fassungen und Tags. KI-Zusammenfassungen, wenn du willst.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/media/archive-dark.webp" />
  <img src="docs/media/archive-light.webp" width="880" alt="Das Archiv: eine Liste von Aufnahmen, eine Notiz mit KI-Zusammenfassung und Aufgaben, ihr Transkript, dann ein Gespräch mit Sprechernamen." />
</picture>

<table>
<tr>
<td width="50%" valign="top"><b>Gespräche.</b> Mikrofon plus Desktop oder eine App, mit Sprechernamen.</td>
<td width="50%" valign="top"><b>Modelle.</b> Whisper, Parakeet, Canary, Cohere. CPU, CUDA oder Vulkan.</td>
</tr>
<tr>
<td width="50%">
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/media/meeting-dark.webp" />
  <img src="docs/media/meeting-light.webp" alt="Ein Gesprächstranskript mit den Sprechern Alex und Jordan und Zeitmarken." />
</picture>
</td>
<td width="50%">
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/media/models-dark.webp" />
  <img src="docs/media/models-light.webp" alt="Die Seite Modelle in den Einstellungen: Modellkarten mit Größe, Grafikspeicher, Sprachen, Lizenz und Hersteller." />
</picture>
</td>
</tr>
</table>

Die Desktop-App gibt es auf Deutsch und Englisch; die Bilder zeigen die englische Oberfläche.

## iPhone

**Überall aufnehmen, dein PC schreibt ab.** Zu Hause übers eigene Netz, unterwegs Ende-zu-Ende-verschlüsselt.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/media/phone-dark.webp" />
  <img src="docs/media/phone-light.webp" width="880" alt="Die iPhone-App: erster Start, Vergleich des Kopplungscodes, der Aufnahme-Bildschirm, eine Aufnahme bei 4:35 und die Sammlung mit den Aufnahmen auf dem Weg zum PC." />
</picture>

Erste Version: selbst bauen ([apps/ios](apps/ios/README.md)), TestFlight ist geplant.

<details>
<summary><b>Handy mit dem PC koppeln</b></summary>

In `~/.config/nurvoice/config.toml`:

```toml
[node]
enabled = true
iroh = true      # unterwegs über ein Relay erreichbar
```

```sh
systemctl --user restart nurvoiced
nurvoicectl pair iphone      # QR-Code mit Einmalcode, 10 Minuten gültig
```

Unterwegs nimmt das Handy eine Adresse, die du einträgst (etwa ein VPN), oder eine Ende-zu-Ende-verschlüsselte [iroh](https://www.iroh.computer/)-Verbindung über ein Relay. Optional und selbst gehostet: [NurVoice Connect](deploy/connect) für Weck-Pushes und Uploads im Hintergrund; es sieht nur Chiffretext. Details in [docs/security.md](docs/security.md) (englisch).

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/media/iphone-dark.webp" />
  <img src="docs/media/iphone-light.webp" width="880" alt="Vier iPhone-Bildschirme: Vergleich des Kopplungscodes, der Aufnahme-Bildschirm, eine lange Notiz bei 4:34 und die Sammlung mit Uploads und Transkripten." />
</picture>

</details>

## Installieren

Die Pakete liegen auf der [Release-Seite](https://github.com/NurRobin/NurVoice/releases), mit `SHA256SUMS`.

| Plattform | Paket | Stand |
|---|---|---|
| Debian, Ubuntu | `nurvoice_*.deb` | täglich im Einsatz (KDE Plasma, Wayland) |
| Arch Linux | `nurvoice-*.pkg.tar.zst` oder `PKGBUILD` | täglich im Einsatz |
| Andere Linux | `NurVoice-*.AppImage` | täglich im Einsatz |
| GNOME, X11-Sitzungen | eines der obigen | nur automatisch getestet |
| Windows 10/11 | `*-untested-Setup.exe` oder `.zip` | experimentell, lief nie auf echter Hardware |
| iPhone | selbst bauen | erste Version |
| macOS | | nicht unterstützt |

Linux: x86-64, glibc 2.39+ (Ubuntu 24.04, Debian 13, aktuelles Arch/Fedora), PipeWire, systemd. Keine Grafikkarte nötig.

<details>
<summary><b>Befehle zum Installieren</b></summary>

```sh
sudo apt install ./nurvoice_*.deb                          # Debian, Ubuntu
sudo pacman -U nurvoice-*.pkg.tar.zst                      # Arch (oder makepkg -si mit PKGBUILD, nurvoice.install und Quellarchiv)
chmod +x NurVoice-*.AppImage && ./NurVoice-*.AppImage install   # AppImage
```

**Tastaturzugriff (Linux).** Die Kürzel lesen `/dev/input`, das Einfügen nutzt `/dev/uinput`. Die Pakete geben beides der Gruppe `nurvoice`:

```sh
sudo usermod -aG nurvoice "$USER"          # danach neu anmelden
systemctl --user enable --now nurvoiced
```

Tastendrücke werden weitergereicht und nie gespeichert; bei gesperrtem Bildschirm gibt der Dienst die Tastaturen frei. Auf einem geteilten Rechner können Gruppenmitglieder mitlesen, was andere tippen. AppImage oder eigener Build: `./NurVoice.AppImage keyboard-access | sudo bash -s -- "$USER"`, oder die Regel in `packaging/linux/70-nurvoice.rules`.

**Windows.** Setup starten, oder das Zip entpacken und `powershell -ExecutionPolicy Bypass -File .\install.ps1` ausführen. Installiert für deinen Benutzer ohne Administratorrechte; die Programme sind nicht signiert, SmartScreen fragt eventuell einmal.

**Grafikkarten.** Mit NVIDIA läuft Whisper in einem CUDA-Build schneller (CUDA 13). Die ONNX-Modelle bleiben auf dem Prozessor, außer ein Selbsttest findet die Grafikkarte schneller (braucht cuDNN 9: `NURVOICE_ONNX_GPU=1 scripts/install.sh`). Ein Modell braucht 0,5 bis 3 GB Platte und Speicher.

</details>

## Erste Schritte

NurVoice öffnen; der Einrichtungsassistent wählt das Mikrofon und lädt ein Modell.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/media/welcome-dark.webp" />
  <img src="docs/media/welcome-light.webp" width="640" alt="Der Einrichtungsassistent: welcome to nurvoice, Sprache der Oberfläche, die drei Kürzel als Tastenkappen." />
</picture>

| Kürzel | Tut |
|---|---|
| <kbd>Strg</kbd> + <kbd>Super</kbd> + <kbd>Leertaste</kbd> halten | ins aktive Fenster diktieren |
| zweimal tippen | Notiz starten, noch einmal drücken beendet sie |
| <kbd>Strg</kbd> + <kbd>Alt</kbd> + <kbd>Super</kbd> + <kbd>Leertaste</kbd> | Gespräch starten oder beenden |

Die Kürzel lassen sich in den Einstellungen ändern. Andere nur mit ihrem Einverständnis aufnehmen.

## Was deinen Rechner verlässt

| Was | Wann |
|---|---|
| Ton deiner Aufnahmen | nie (wird lokal abgeschrieben) |
| Aufnahmen vom Handy | nur an deinen eigenen PC, direkt oder Ende-zu-Ende-verschlüsselt |
| Sprachmodell (Hugging Face) | wenn du eins auswählst |
| Transkripte von Notizen und Gesprächen | nur mit eingeschalteter KI-Zusammenfassung, an den Anbieter deiner Wahl (auch lokal) |
| Versionsabfrage (GitHub) | nur wenn du sie erlaubst; nie bei Paketen |
| Diagnose | nur als Zip, das du selbst verschickst |

Kein Konto, keine Telemetrie, kein Absturz-Upload. Was jedes Programm erreicht: [docs/security.md](docs/security.md) (englisch).

<details>
<summary><b>Rechte, Datenordner, Deinstallieren</b></summary>

- **Rechte:** Tastatur (oben), Mikrofon und Ton des Rechners nur während einer Aufnahme, Zwischenablage und aktives Fenster zum Einfügen, Netz nur für die Tabelle oben.
- **Daten:** Einstellungen in `~/.config/nurvoice/config.toml`, Aufnahmen, Transkripte und Modelle in `~/.local/share/nurvoice`, Protokoll mit `journalctl --user -u nurvoiced`. Windows: `%APPDATA%\NurVoice` und `%LOCALAPPDATA%\NurVoice`.
- **Deinstallieren:** `sudo apt remove nurvoice`, `sudo pacman -R nurvoice`, `./NurVoice-*.AppImage uninstall`, `scripts/uninstall.sh` oder unter Windows Einstellungen > Apps. Paketmanager lassen deine Aufnahmen liegen; zum Entfernen die Ordner oben löschen.

</details>

## Aus dem Quellcode bauen

Braucht Rust (stable), CMake, Clang, pkg-config und die Entwicklungsdateien von PipeWire, D-Bus, xkbcommon, Wayland, fontconfig und OpenSSL.

```sh
sudo apt install build-essential cmake clang libclang-dev pkg-config libssl-dev \
  libpipewire-0.3-dev libspa-0.2-dev libdbus-1-dev libxkbcommon-dev \
  libwayland-dev libfontconfig1-dev libfreetype-dev
packaging/linux/build.sh                                            # CPU-Build
NURVOICE_ASR_FEATURES=cuda,onnx,ort-cuda packaging/linux/build.sh   # NVIDIA-Build
cargo test --workspace
packaging/deb/build-deb.sh && packaging/appimage/build-appimage.sh  # target/packages
```

`scripts/install.sh` und `scripts/install-ui.sh` installieren stattdessen nach `~/.local`. iPhone: [apps/ios/README.md](apps/ios/README.md). Server und Connect: [`deploy/`](deploy). Übersetzen: [englische README](README.md#building-from-source).

## Mitmachen

Fehlerberichte, Übersetzungen, Tests auf anderen Desktops und Code sind willkommen: [CONTRIBUTING.md](CONTRIBUTING.md). Sicherheitsprobleme: [SECURITY.md](SECURITY.md). [Verhaltenskodex](CODE_OF_CONDUCT.md).

## Lizenz

GPL-3.0-or-later ([LICENSE](LICENSE)). Schriften Archivo und Doto: SIL OFL. Einkompilierte Bibliotheken: [THIRD-PARTY-LICENSES.md](THIRD-PARTY-LICENSES.md).

<details>
<summary><b>Lizenzen der Sprachmodelle</b></summary>

Modelle werden getrennt heruntergeladen und behalten ihre eigenen Lizenzen.

| Modell | Lizenz | Von |
|---|---|---|
| Whisper (turbo, small) | MIT | OpenAI, konvertiert von den ggml-Autoren |
| Silero VAD | MIT | Silero Team |
| Parakeet TDT 0.6B v3, Canary 1B v2 | CC-BY-4.0 | NVIDIA, ONNX (int8) von Dritten |
| Streaming Sortformer 4spk v2 (Sprecher) | CC-BY-4.0 | NVIDIA, ONNX von Dritten |
| Cohere Transcribe | Apache-2.0 | Cohere Labs, ONNX (int8) von Dritten |

NVIDIAs cuDNN steht unter NVIDIAs Lizenz und ist nicht Teil von NurVoice.

</details>
