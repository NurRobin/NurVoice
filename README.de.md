<div align="center">

<img src="dist/nurvoice.svg" width="88" alt="" />

# nurvoice.

**Lokale Spracherkennung für Linux, dazu eine iPhone-App, die an deinen eigenen PC schickt.**

[English](README.md) · **Deutsch**

[![Release](https://img.shields.io/github/v/release/NurRobin/NurVoice?style=flat-square&color=121212&label=release)](https://github.com/NurRobin/NurVoice/releases) [![Lizenz: AGPL-3.0-or-later](https://img.shields.io/badge/lizenz-AGPL--3.0--or--later-121212?style=flat-square)](LICENSE) [![Linux](https://img.shields.io/badge/linux-KDE%20%C2%B7%20GNOME%20%C2%B7%20Wayland%20%C2%B7%20X11-121212?style=flat-square)](#installieren) [![Windows](https://img.shields.io/badge/windows-experimentell-ff5500?style=flat-square)](#installieren) [![iPhone](https://img.shields.io/badge/iphone-selbst%20bauen-121212?style=flat-square)](#iphone)

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/media/hero-dark.webp" />
  <img src="docs/media/hero-light.webp" width="880" alt="Strg+Meta+Leertaste wird gehalten: eine kleine Pille zeigt den Mikrofonpegel, dann drei Punkte, dann PASTED, und der Satz erscheint im Textfeld. Danach nimmt ein iPhone eine Notiz auf, sie wandert zum PC und öffnet sich dort als Transkript mit KI-Zusammenfassung." />
</picture>

[Herunterladen](https://github.com/NurRobin/NurVoice/releases/latest) · [Installieren](#installieren) · [iPhone](#iphone) · [Selbst hosten](#selbst-hosten) · [Datenschutz](#was-deinen-rechner-verlässt) · [Sicherheit](docs/security.md) · [Changelog](CHANGELOG.md)

</div>

## Warum

- Schreibt auf deinem eigenen Rechner ab
- Geht in jeder App, Wayland und X11
- Behält jede Aufnahme, durchsuchbar
- iPhone nimmt auf, dein PC schreibt
- Kein Konto, keine Telemetrie, AGPL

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

Außerdem dabei: Notizen und Gespräche als Markdown in einem Notizordner, den Obsidian öffnen kann, ein Tray-Symbol, ein Einrichtungsassistent, eine Seite, die zeigt, was wo gespeichert ist, und es löscht, und Feedback direkt aus der App. Die Desktop-App gibt es auf Deutsch und Englisch; die Bilder zeigen die englische Oberfläche.

## iPhone

**Überall aufnehmen, dein PC schreibt ab.** Zu Hause übers eigene Netz, unterwegs Ende-zu-Ende-verschlüsselt.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/media/phone-dark.webp" />
  <img src="docs/media/phone-light.webp" width="880" alt="Die iPhone-App: erster Start, Vergleich des Kopplungscodes, der Aufnahme-Bildschirm, eine Aufnahme bei 4:35 und die Sammlung mit den Aufnahmen auf dem Weg zum PC." />
</picture>

- Taste halten für einen Schnipsel, antippen für eine lange Notiz, oder ein Gespräch aufnehmen
- Ein Push sagt Bescheid, wenn das Transkript fertig ist
- Apple-Watch-App, Widgets, Live Activity, Kontrollzentrum und Kurzbefehle
- Die Warteschlange sagt, warum eine Aufnahme wartet und wann sie es wieder versucht
- Das Handy kann auch Funkmikrofon für den PC sein

Noch nicht im App Store: selbst bauen ([apps/ios](apps/ios/README.md)), eine öffentliche TestFlight-Beta ist geplant. Die App ist auf Englisch und Deutsch, nach Systemsprache.

<details>
<summary><b>Handy mit dem PC koppeln</b></summary>

1. In der Desktop-App **Einstellungen → Geräte** öffnen und „geräte dürfen sich verbinden“ einschalten.
2. Einen Namen fürs Handy eintippen und einen Code erstellen. Es erscheint ein QR-Code; er gilt einmal und 10 Minuten lang.
3. Mit der iPhone-App scannen und den Schritten dort folgen.

Im Terminal zeigt `nurvoicectl pair iphone` denselben QR-Code.

Zu Hause findet das Handy den PC von selbst. Unterwegs nimmt es eine Adresse, die du einträgst (etwa ein VPN), oder eine Ende-zu-Ende-verschlüsselte [iroh](https://www.iroh.computer/)-Verbindung über ein Relay, die du in `~/.config/nurvoice/config.toml` einschaltest:

```toml
[node]
enabled = true
iroh = true      # unterwegs über ein Relay erreichbar
```

Push-Meldungen und Uploads im Hintergrund laufen über [NurVoice Connect](#selbst-hosten), das nur Chiffretext sieht. Details in [docs/security.md](docs/security.md) (englisch).

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/media/iphone-dark.webp" />
  <img src="docs/media/iphone-light.webp" width="880" alt="Vier iPhone-Bildschirme: Vergleich des Kopplungscodes, der Aufnahme-Bildschirm, eine lange Notiz bei 4:34 und die Sammlung mit Uploads und Transkripten." />
</picture>

</details>

## Selbst hosten

Alles, womit das Handy spricht, kann auf deinen eigenen Maschinen laufen. Beide Teile sind optional.

- **Headless-Server** (`nurvoice-server`): der Transkriptionsdienst des PCs für eine Maschine ohne Desktop, etwa einen Heimserver oder einen Container. Das Profil in `server.toml` legt fest, was er tut: `gateway` verteilt nur, `gpu` schreibt ab und verteilt auf Wunsch, `home` ergänzt einen Zwischenspeicher oder ein Archiv, `cloud` nimmt Zusagen von Connect an. Mit `[processor]` geht Audio an einen externen Dienst. Das meldet `/health` als `external_processor: true`. Docker- und systemd-Dateien: [deploy/server](deploy/server). Die Releases enthalten ein schlankes `.deb` (Router und Cache, x86-64 und arm64) und die Container-Images (`docker load < DATEI`).
- **NurVoice Connect** (`nurvoice-connect`): Weck-Pushes ohne Inhalt, ein iroh-Relay und ein verschlüsseltes Postfach, über das das Handy im Hintergrund hochladen kann. Es hat keine Konten und kann nicht lesen, was es speichert. Docker-Dateien und eine VPS-Einrichtung: [deploy/connect](deploy/connect).

**Eigene Geräte am Server:** Für `gateway`, `gpu` und `home` mit lokalem Unix-Socket, HTTPS und einer erreichbaren Adresse erzeugt `nurvoicectl --server pair NAME` einen Gerätecode. Nur für eigene Geräte verwenden: Sie dürfen die Geräteliste abgleichen und bei `home` auf das gemeinsame Archiv oder den Cache zugreifen. Am Handy nach dem Scannen als eigenes Gerät bestätigen. Am PC `nurvoicectl pair-peer TICKET` verwenden. Bei einer bestätigten HTTPS-Kopplung speichert der PC das Ziel selbst und verbindet sich nach dem Neustart. Bricht die Kopplung unterwegs ab, denselben Befehl mit demselben Ticket wiederholen. `--client` bleibt für reine Transkriptionsclients. `join` am Gateway ist ebenfalls nur ein Clientzugang; er nimmt das Gateway nicht in die Geräteliste des PCs auf.

**Entferntes Gerät erneut koppeln:** Auf dem entfernten PC `nurvoicectl renew-device --yes` ausführen, auf einem Server `nurvoicectl --server renew-device --yes`. Danach den Dienst neu starten und mit einem neuen Code koppeln. Dabei wechseln Geräte-ID und Schlüssel. Die bisherigen Gerätekopplungen müssen erneuert werden. Das Archiv bleibt erhalten, die alte Identität bleibt gesperrt.

Bewahre beim Wechsel von `roles` zu `profile` die alte `server.toml` auf. Ältere Versionen lehnen `profile` ab. Prüfe vor einem Rollback die gesicherte Datei mit dem alten Binary und `--config server.toml --check`.

Was jeder der beiden sehen kann: [docs/security.md](docs/security.md) (englisch). NurVoice steht unter der AGPL: Wer ein verändertes NurVoice anderen über ein Netzwerk anbietet, muss ihnen dessen Quelltext anbieten.

### Ein Gateway auf dem Raspberry Pi

Ein kleiner Rechner, der immer läuft und Aufträge an deinen PC weitergibt, damit Handys und Skripte eine Adresse haben. Er braucht ein 64-Bit-System mit `systemd` und mindestens Debian 12 (Raspberry Pi OS bookworm) oder Ubuntu 22.04. Die Befehle `join` und `pair --client` kommen mit dem Release nach 0.1.1.

1. **64 Bit?** `uname -m` meldet `aarch64`, `dpkg --print-architecture` meldet `arm64`. Ein 32-Bit-System (`armhf`) wird nicht unterstützt.
2. **Herunterladen:** `nurvoice-server_*_arm64.deb`, `nurvoice-cli_*_arm64.deb`, `SHA256SUMS` und `SHA256SUMS.minisig` von der [Releases-Seite](https://github.com/NurRobin/NurVoice/releases) in einen Ordner (auf x86-64-Rechnern die `amd64`-Dateien).
3. **Prüfen** (siehe „Download prüfen“ unten):
   ```sh
   minisign -Vm SHA256SUMS -P RWTkuSPKXSlaPw37KJ+/4nPYzOm3Sutv0AkxWaa+CvGiv4C6ZtebiT+j
   sha256sum -c --ignore-missing SHA256SUMS
   ```
4. **Beide Pakete in einem Befehl installieren:** `sudo apt install ./nurvoice-server_*_arm64.deb ./nurvoice-cli_*_arm64.deb`. `nurvoice-cli` ist `nurvoicectl`. Auf einem Rechner mit dem Desktop-Paket dieses Releases (`0.2.0-1` oder neuer) genügt `nurvoice-server`: Es nimmt das Desktop-Paket statt `nurvoice-cli`, und spätere Server-Updates lassen das Desktop-Paket in Ruhe. Ein älteres Desktop-Paket (0.1.1 oder das 0.2.0 ohne das `-1`) muss zuerst aktualisiert werden, sonst schlägt apt vor, es zu entfernen.
5. **Einrichten.** `init gateway` schreibt eine neue `server.toml` mit `profile = "gateway"`. Für Clients im LAN entferne das `#` vor `https` und `public_urls` und trage dort die Adresse des Raspberry Pi ein. Ohne diese beiden Zeilen ist nur der lokale Socket aktiv.
   ```sh
   nurvoice-server init gateway
   editor server.toml
   nurvoice-server --config server.toml --check
   sudo install -m640 server.toml /etc/nurvoice-server/server.toml
   ```
   `install -m640` gibt der Gruppe `nurvoice-config` Leserechte. Die private Datei von `init` wäre für den Dienst sonst nicht lesbar. Das Paket liefert die Vorlagen unter `/usr/share/nurvoice-server/`. Wenn du zusätzlich einen Sync-Cache brauchst, nimm dort `server.example.toml` statt `server.gateway.example.toml`. Die Kombination aus Router und Cache nutzt noch `roles`.
6. **Starten:** `sudo systemctl enable --now nurvoice-server`. Prüfe den Dienst mit `sudo curl --unix-socket /run/nurvoice-server/server.sock http://localhost/health`. Der Socket gehört dem Dienst, daher braucht die CLI hier `sudo`. Ein Paketupdate startet einen laufenden Dienst neu.
7. **Am PC** (mit eingeschalteter Knoten-API): `nurvoicectl pair gateway foreign` gibt einen Kopplungscode aus (und einen QR-Code), der einmal gilt.
8. **Am Gateway:** `sudo nurvoicectl join -` und den Code einfügen (mit Strg-D abschließen); `sudo nurvoicectl join` ohne Argument fragt ihn verdeckt ab. Der PC wird im Datenordner des Servers gemerkt, nichts in `server.toml`. Mit aktiviertem LAN-Zugriff: `sudo nurvoicectl pair phone --client`.
9. **Ausprobieren:** `sudo nurvoicectl transcribe nachricht.m4a` am Gateway schickt die Datei über den Router an den PC und gibt den Text aus.

Derselbe schlanke Server ist das Container-Image `nurvoice-server-lean_*_arm64.tar.gz` (`_amd64` auf x86-64). Lege [docker-compose.lean.yml](deploy/server/docker-compose.lean.yml) und die Image-Datei in einen leeren Ordner und führe dort die Befehle aus. Die normale `docker-compose.yml` baut das volle Image aus dem Quelltext.

```sh
docker load < nurvoice-server-lean_*_arm64.tar.gz
docker run --rm --entrypoint cat nurvoice-server:lean /etc/nurvoice-server/server.gateway.example.toml >server.toml
editor server.toml    # für LAN: https und public_urls wie in Schritt 5
sudo chown 10001:10001 server.toml && sudo chmod 600 server.toml    # der Benutzer des Containers liest sie
docker compose -f docker-compose.lean.yml up -d
docker compose -f docker-compose.lean.yml exec server nurvoicectl join -   # dann der Code des PCs, wie in Schritt 8
```

Compose startet `nurvoice-server:lean` schreibgeschützt, ohne Capabilities, mit dem Gateway-Beispiel und einem privaten tmpfs für den Socket von `nurvoicectl` (`/run/nurvoice-server`, zu für alle außer dem Benutzer des Containers). Dasselbe als ein Befehl: `docker run -d --name nurvoice-server --read-only --cap-drop ALL --tmpfs /run/nurvoice-server:uid=10001,gid=10001,mode=0700 -v nurvoice-server-data:/var/lib/nurvoice-server -v "$PWD/server.toml:/etc/nurvoice-server/server.toml:ro" -p 7473:7473 nurvoice-server:lean`. Am PC bleibt Schritt 7 gleich. Auf dem Gateway nutzt du dann `docker exec -it nurvoice-server nurvoicectl ...`. Die Images mit Sprach-Worker sind `nurvoice-server-full_*_amd64.tar.gz` (und `-full-compat` für Prozessoren mit AVX und F16C, aber ohne AVX2, FMA oder BMI2, etwa Ivy Bridge; langsamer).

## Installieren

Die Pakete liegen auf der [Release-Seite](https://github.com/NurRobin/NurVoice/releases).

| Plattform | Paket | Stand |
|---|---|---|
| Debian, Ubuntu | `nurvoice_*_amd64.deb` | täglich im Einsatz (KDE Plasma, Wayland) |
| Arch Linux | `nurvoice-*.pkg.tar.zst` oder `PKGBUILD` | täglich im Einsatz |
| Andere Linux | `NurVoice-*-x86_64.AppImage` | täglich im Einsatz |
| GNOME, X11-Sitzungen | eines der obigen | nur automatisch getestet |
| Windows 10/11 | `NurVoice-*-experimental-Setup.exe` oder `NurVoice-*-windows-x64-experimental.zip` | experimentell: läuft auf dem Laptop des Maintainers (Transkription auf dem Prozessor); der Vulkan-Build für die Grafikkarte ist auf echter Hardware noch nicht ausprobiert |
| iPhone | selbst bauen | erste Version, öffentliches TestFlight geplant |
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

**Windows.** Setup starten, oder das Zip entpacken und `powershell -ExecutionPolicy Bypass -File .\install.ps1` ausführen. Installiert für deinen Benutzer ohne Administratorrechte; die Programme sind nicht signiert, SmartScreen fragt eventuell einmal. Super ist unter Windows die Windows-Taste.

**Grafikkarten.** Mit NVIDIA läuft Whisper in einem CUDA-Build schneller (CUDA 13). Die ONNX-Modelle bleiben auf dem Prozessor, außer ein Selbsttest findet die Grafikkarte schneller (braucht cuDNN 9: `NURVOICE_ONNX_GPU=1 scripts/install.sh`). Ein Modell braucht 0,5 bis 3 GB Platte und Speicher.

**Warteschlange.** Mit `gpu_wait = "idle"` wartet NurVoice vor langen Memos und Handy-Uploads auf eine ruhige Minute (unter 50 % GPU-Last, mindestens 2560 MiB jetzt frei). Unter Linux mit NVIDIA ergänzt NurVoice den Treiberverlauf im Arbeitsspeicher. Dazu liest es auch bei leerer Warteschlange alle paar Sekunden die letzten Messwerte aus, sofern die Spracherkennung die GPU nutzt. Nach dem Start oder einer Messlücke wartet es nur die noch fehlende Zeit. Windows misst ab dem ersten Auftrag auf der ausgewählten Karte. Last, die NurVoice selbst erzeugt, zählt nicht: Nach eigener Arbeit prüft der nächste Auftrag nur ein bis zwei Sekunden lang, ob die Karte ruhig ist. Last anderer Programme davor oder danach lässt Aufträge weiterhin warten.

In `config.toml` gilt vor dem ersten Abschnitt standardmäßig `gpu_wait = "idle"`. Der Server startet wie bisher sofort (`gpu_wait = "never"` unter `[worker]`). `never` überspringt auch die Speicherprüfung. Bei `idle` kannst du `gpu_min_free_vram_mb` an deine Karte anpassen. Unter Linux und Windows laufen Hintergrundaufträge mit niedriger CPU- und I/O-Priorität, Diktate mit normaler Priorität. Auf NVIDIA-Grafikkarten für Endkunden sinkt die GPU-Priorität dadurch nicht.

</details>

<details>
<summary><b>Download prüfen</b></summary>

Jedes Release hat `SHA256SUMS` und dessen minisign-Signatur `SHA256SUMS.minisig`. Im Ordner mit den Downloads:

```sh
minisign -Vm SHA256SUMS -P RWTkuSPKXSlaPw37KJ+/4nPYzOm3Sutv0AkxWaa+CvGiv4C6ZtebiT+j
sha256sum -c --ignore-missing SHA256SUMS
```

Die erste Zeile prüft, dass die Liste vom Release-Schlüssel stammt, die zweite, dass deine Dateien zur Liste passen. Die Updates in der App (AppImage und Windows-Setup) machen dieselbe Prüfung, bevor sie etwas installieren.

</details>

## Erste Schritte

NurVoice öffnen; der Einrichtungsassistent wählt das Mikrofon und lädt ein Modell. Ohne Modell zeigt die App KEIN SPRACHMODELL, und ein Diktat bringt nur einen Hinweis, der auf Einstellungen → Modelle zeigt.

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

## Eine Datei per Skript oder Agent transkribieren

Wenn `nurvoiced` läuft und ein Sprachmodell installiert ist, geht das über den lokalen Socket ohne Kopplung:

```sh
nurvoicectl transcribe message.opus > message.txt
nurvoicectl transcribe interview.m4a --lang en --model whisper-turbo-q8 --json --keep
```

Der Befehl liest Ogg Opus (`.opus`, `.ogg`), M4A (AAC), MP3 und WAV. Eine Datei darf höchstens 64 MiB groß und 20 Minuten lang sein.
Auf stdout steht nur der Text. Mit `--json` bekommst du `text`, `language` (eingestellte Sprache oder `auto`), `model` und `segments` (`start_ms`, `end_ms`, `text`). Bei Fehlern geht die Meldung an stderr und der Exit-Code ist ungleich null.

Der Dienst verarbeitet lokale Dateien einzeln. Diktate haben Vorrang. Ab welcher Länge eine Datei auf eine freie Grafikkarte wartet, richtet sich nach der Einstellung für Notizen. `--lang` und `--model` gelten nur für diese Datei.

Nur mit `--keep` landen Ton und Transkript als Notiz im Archiv. Wenn du KI-Zusammenfassungen aktiviert hast, bekommt dann auch der eingestellte Anbieter das Transkript.

### Gateway ohne eigenes Sprachmodell

`nurvoice-server init gateway` schreibt eine [server.toml](deploy/server/server.gateway.example.toml) ins aktuelle Verzeichnis. Mit `--out PFAD` wählst du einen anderen Ort. Vorhandene Dateien bleiben unverändert. Für LAN-Clients aktiviere `https` und `public_urls`. Installiere die Datei für den Dienst lesbar unter `/etc/nurvoice-server/server.toml` und starte ihn. Führe auf jedem PC mit aktivierter Knoten-API `nurvoicectl pair gateway foreign` aus. Auf dem Gateway brauchst du das Benutzerkonto, dem der Socket gehört:

```sh
nurvoicectl join - < ticket.txt       # einen NV1-Code von stdin lesen
nurvoicectl transcribe nachricht.m4a
nurvoicectl pair automation --client   # optional: eigener Code für einen LAN-Client
```

Für die verdeckte Eingabe starte `nurvoicectl join` ohne Argument. `join NV1...` funktioniert weiterhin, aber der Code kann in der Prozessliste und im Shell-Verlauf stehen. `pair NAME foreign` geht an den Desktop-Dienst, `pair NAME --client` immer an den Server.

Das Gateway schickt die Aufnahme als fremden Auftrag an einen gekoppelten PC. Fällt der aus, kann ein anderer übernehmen. Läuft lokal auch `nurvoiced`, wählst du mit `nurvoicectl --server transcribe nachricht.m4a` das Gateway. Einen abweichenden Socket-Pfad gibst du direkt nach `--server` an. `--keep` braucht den Desktop-Dienst.

## Was deinen Rechner verlässt

| Was | Wann |
|---|---|
| Ton von Desktop-Aufnahmen | bleibt bei lokaler Transkription auf diesem PC |
| Dateien für `nurvoicectl transcribe` | Wenn `nurvoiced` nicht läuft und ein Gateway-Socket vorhanden ist oder du `--server` wählst, schickt das Gateway den Ton an einen gekoppelten Rechner. |
| Aufnahmen vom Handy | nur an deinen eigenen PC, direkt oder Ende-zu-Ende-verschlüsselt |
| Sprachmodell (Hugging Face) | wenn du eins auswählst |
| Transkripte von Notizen und Gesprächen | nur mit eingeschalteter KI-Zusammenfassung, an den Anbieter deiner Wahl (auch lokal) |
| Weck-Pushes fürs Handy | nur mit eingerichtetem Connect-Server; sie tragen keinen Transkripttext |
| Versionsabfrage (GitHub) | nur wenn du sie erlaubst; nie bei Paketen |
| Diagnose | nur als Zip, das du selbst verschickst |

Kein Konto, keine Telemetrie, kein Absturz-Upload. Was jedes Programm erreicht: [docs/security.md](docs/security.md) (englisch).

<details>
<summary><b>Rechte, Datenordner, Deinstallieren</b></summary>

- **Rechte:** Tastatur (oben), Mikrofon und Ton des Rechners nur während einer Aufnahme, Zwischenablage und aktives Fenster zum Einfügen, Netz nur für die Tabelle oben.
- **Daten:** Einstellungen in `~/.config/nurvoice/config.toml`, Aufnahmen, Transkripte und Modelle in `~/.local/share/nurvoice`, Protokoll mit `journalctl --user -u nurvoiced`. Windows: `%APPDATA%\NurVoice` und `%LOCALAPPDATA%\NurVoice`.
- **Einstellungen zurücksetzen:** Mit `nurvoicectl config reset`, deiner Bestätigung und einem Neustart von `nurvoiced` gelten wieder die Standardwerte, auch für die Aufbewahrung von Audio.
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

`scripts/install.sh` und `scripts/install-ui.sh` installieren stattdessen nach `~/.local`. iPhone: [apps/ios/README.md](apps/ios/README.md). Server und Connect: [`deploy/`](deploy). Nach einer Änderung an den Abhängigkeiten erneuert `scripts/licenses.sh` die `THIRD-PARTY-LICENSES.md`. Übersetzen: [englische README](README.md#building-from-source).

## Mitmachen

Fehlerberichte, Übersetzungen, Tests auf anderen Desktops (und unter Windows) und Code sind willkommen: [CONTRIBUTING.md](CONTRIBUTING.md). In der App schickt **Einstellungen → Feedback** eine Meldung, getippt oder gesprochen. Sicherheitsprobleme: [SECURITY.md](SECURITY.md). [Verhaltenskodex](CODE_OF_CONDUCT.md).

## Lizenz

AGPL-3.0-or-later ([LICENSE](LICENSE)). Schriften Archivo und Doto: SIL OFL. Einkompilierte Bibliotheken: [THIRD-PARTY-LICENSES.md](THIRD-PARTY-LICENSES.md).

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
