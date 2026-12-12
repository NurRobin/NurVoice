# ASR-Langzeittest

`tests/asr-long.sh` startet nur `asr-bench` und das ASR-Kind, nicht den Dienst.
Modelle müssen lokal installiert sein; der Test läuft nicht mit `cargo test`.

```sh
cargo build --locked --release -p nurvoiced --bin asr-bench
scripts/build-asr.sh cpu
tests/asr-long.sh
```

Der Test vergleicht die englischen Einzelsätze mit zwei Zusammenschnitten:
Einmal alle Sätze mit 600 ms Pause und einmal rund vier Minuten mit variierenden
Pausen und wechselnder Satzreihenfolge. Er schlägt fehl, wenn die WER mehr als
zwei Prozentpunkte über der WER derselben Einzelsätze liegt oder ein einzeln gut
verstandener Satz im Zusammenschnitt fast vollständig fehlt. Die Satzabdeckung
berücksichtigt jedes Vorkommen einzeln, auch wenn ein Satz wiederholt wird.

`NURVOICE_VOICE_DIR` kann zusätzlich auf einen privaten deutschen Testsatz mit
`sentences.json` (Liste der Referenztexte) und `wav/s00.wav`, `wav/s01.wav` usw.
zeigen. Private Aufnahmen bleiben außerhalb des Repositories; das Skript gibt
keine Transkripte aus.

Für einen Vergleich kann das Skript eine kommaseparierte Modellliste als
Argument erhalten. Mit `asr-bench … --models … --long` lassen sich die gleichen
Aufnahmen ohne Abbruchschwelle messen; `--cpu` erzwingt die CPU, ohne `--cpu`
versucht das Programm die GPU. `NURVOICE_ASR_BIN` kann auf ein bestimmtes
ASR-Binary zeigen, etwa für einen Vorher-nachher-Vergleich. Für direkte
Messungen setzt `NURVOICE_CONFIG` die passende Sprache (`en` bzw. `de`).
`--summary-only` unterdrückt die Transkripte.
