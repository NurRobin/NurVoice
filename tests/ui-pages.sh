#!/usr/bin/env bash
# Pictures of every page of the app, in English and German, for a look
# before a release: the main window (empty list, the demo examples, each kind
# of recording open, the gespräch sheet), every settings page and its open
# parts (languages, guide, AI, delete questions) and every step of the setup
# assistant. Invisible: nested KWin, private D-Bus, own HOME and data
# folder, test keyboard, test daemon with the protocol stub (no model, no
# microphone, no download; NV_MODELLE=demo for the model cards).
#
# Usage: tests/ui-pages.sh SHOTS_DIR
#   pictures into SHOTS_DIR/en and SHOTS_DIR/de, named NN-page[-WxH].png
#   UI_PAGES_SIZES="1360x820 960x600"   window sizes to take each page in
#     (default: the app's own size 1360x820 and its smallest, 960x560)
#   UI_PAGES_LANGS="en de"   which interface languages
#   UI_PAGES_ONLY=regex      only pages whose name matches
#   NURVOICE_BIN=dir: the programs in dir instead of target/release
# Red when a picture is missing or the app panicked; what the pictures show
# has to be looked at.
# Needs: cargo build --release -p nurvoiced -p nurvoice-ipc -p nurvoice-ui --bins
set -euo pipefail
cd "$(dirname "$0")/.."
source tests/guard.sh
drop_gpu_lock
trap_signals
export BIN=${NURVOICE_BIN:-$PWD/target/release} SHOTS=${1:?usage: tests/ui-pages.sh SHOTS_DIR} GUARD=$PWD/tests/guard.sh LIB=$PWD/tests/perf-lib.sh
export UI_PAGES_SIZES=${UI_PAGES_SIZES:-1360x820 960x560} UI_PAGES_LANGS=${UI_PAGES_LANGS:-en de} UI_PAGES_ONLY=${UI_PAGES_ONLY:-.}
for b in nurvoiced nurvoice-ui nurvoicectl fake-kbd asr-stub; do
  [ -x "$BIN/$b" ] || { echo "missing $BIN/$b (see Needs: above)"; exit 1; }
done
WORK=$(mktemp -d "${TMPDIR:-/tmp}/nurvoice-pages.XXXXXX")
export WORK TAG=pages-${WORK##*.}
trap 'rc=$?; if [ $rc -eq 0 ]; then rm -rf "$WORK"; else echo "logs kept in $WORK"; fi' EXIT

dbus-run-session -- bash <<'INNER'
set -euo pipefail
source "$GUARD"
source "$LIB"
trap_signals
PIDS=()
trap 'for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; end_jobs; end_bus_helpers' EXIT
mkdir -p "$WORK/home"
export HOME=$WORK/home XDG_CONFIG_HOME=$WORK/home/.config XDG_DATA_HOME=$WORK/home/.local/share XDG_CACHE_HOME=$WORK/home/.cache
export NURVOICE_SOUND_SINK=nv_pages_no_such_sink NURVOICE_ASR_BIN=$BIN/asr-stub
nested_kwin 1400 900
headless_check
test_kbd
red=0
for LANG_UI in $UI_PAGES_LANGS; do
  OUT=$SHOTS/$LANG_UI
  mkdir -p "$OUT"
  # set up: the daemon and the app share this config
  CFG=$WORK/config-$LANG_UI.toml
  # a file in place of the speech model: the service counts as ready (first-start.sh shows the state without one)
  : >"$WORK/model.bin"
  printf 'ui_language = "%s"\nnotify = false\nsounds = false\nsnippet_paste = false\nmic = "nv_pages_no_such_mic"\nmodel = "%s"\nsetup_done = true\n' "$LANG_UI" "$WORK/model.bin" >"$CFG"
  # first start: nothing set up yet, for the assistant
  NEU=$WORK/config-neu-$LANG_UI.toml
  printf 'ui_language = "%s"\nnotify = false\nsounds = false\nsnippet_paste = false\nmic = "nv_pages_no_such_mic"\n' "$LANG_UI" >"$NEU"
  rm -rf "$WORK/data"
  if [ -n "${D:-}" ]; then kill "$D" 2>/dev/null || true; wait "$D" 2>/dev/null || true; fi
  test_daemon "$CFG"
  shot() {  # $1 name, $2 config, the rest: env for the app
    local name=$1 cfg=$2 p size file
    shift 2
    [[ $name =~ $UI_PAGES_ONLY ]] || return 0
    for size in $UI_PAGES_SIZES; do
      file=$name-$size
      env NURVOICE_DATA_DIR="$WORK/data" NURVOICE_SOCKET="$WORK/nv.sock" NURVOICE_CONFIG="$cfg" \
        NV_GROESSE="$size" "$@" "$BIN/nurvoice-ui" >>"$WORK/ui-$LANG_UI.log" 2>&1 &
      p=$!
      sleep 3
      spectacle -b -n -f -o "$OUT/$file.png" >/dev/null 2>&1 || true
      kill "$p" 2>/dev/null || true
      wait "$p" 2>/dev/null || true
      if [ -s "$OUT/$file.png" ]; then echo "ok   $LANG_UI/$file.png"; else echo "RED: no picture $LANG_UI/$file"; red=1; fi
    done
  }
  a=(NV_ASSISTENT=nie)
  # main window
  shot 00-leer "$CFG" "${a[@]}"
  shot 01-liste "$CFG" "${a[@]}" NV_DEMO=1
  shot 02-gespraech-transkript "$CFG" "${a[@]}" NV_DEMO=1 NV_OFFEN=-1 NV_REITER=transkript
  shot 03-gespraech-ueberblick "$CFG" "${a[@]}" NV_DEMO=1 NV_OFFEN=-1 NV_REITER=ueberblick
  shot 04-gespraech-notiz "$CFG" "${a[@]}" NV_DEMO=1 NV_OFFEN=-1 NV_REITER=notiz
  shot 05-memo "$CFG" "${a[@]}" NV_DEMO=1 NV_OFFEN=-3
  shot 06-kurzdiktat "$CFG" "${a[@]}" NV_DEMO=1 NV_BEREICH=schnipsel NV_OFFEN=-2
  shot 07-wartend "$CFG" "${a[@]}" NV_DEMO=1 NV_OFFEN=-4
  # recordings of the daemon's own archive (only those can be deleted)
  python3 -I "$PWD/tests/perf-fill.py" "$WORK/data/nurvoice.db" 40
  memo=$(python3 -I -c 'import sqlite3,sys; print(sqlite3.connect(sys.argv[1]).execute("select min(id) from recordings where kind=?", ("memo",)).fetchone()[0])' "$WORK/data/nurvoice.db")
  # Synthetic station timestamps for the recording sheet and the CLI.
  python3 -I - "$WORK/data/nurvoice.db" "$memo" <<'PY'
import json, sqlite3, sys
with sqlite3.connect(sys.argv[1]) as db:
    rid = int(sys.argv[2])
    start = db.execute("SELECT created_at FROM recordings WHERE id=?", (rid,)).fetchone()[0] * 1000
    steps = [(0, "latched"), (64000, "stopped"), (64020, "saved"), (64024, "queued"),
             (64100, "waiting_gpu"), (89100, "loading"), (90000, "transcribing"),
             (92800, "done"), (92802, "delivered")]
    timeline = [{"reason": reason, "at_ms": start + ms} for ms, reason in steps]
    timeline[4].update(gpu_pct=72, window_s=60)
    db.execute("UPDATE recordings SET timeline=? WHERE id=?", (json.dumps(timeline), rid))
PY
  ctl timeline "$memo" | grep -q 'waiting_gpu'
  shot 14-verlauf "$CFG" "${a[@]}" NV_OFFEN="$memo" NV_REITER=verlauf
  shot 08-loeschen-frage "$CFG" "${a[@]}" NV_OFFEN="$memo" NV_DATEN=loeschen
  shot 11-archiv "$CFG" "${a[@]}"
  shot 12-schnipsel "$CFG" "${a[@]}" NV_BEREICH=schnipsel
  shot 13-notizen "$CFG" "${a[@]}" NV_DEMO=1 NV_BEREICH=notizen
  shot 09-gespraech-blatt "$CFG" "${a[@]}" NV_GESPRAECH=1
  shot 10-anleitung "$CFG" "${a[@]}" NV_EINST_ZU=anleitung
  # settings, by their names in the rail
  n=20
  for seite in aufnahme mikrofon erkennung modelle ki klang anzeige dienst geraete daten updates lizenzen feedback; do
    shot "$n-einst-$seite" "$CFG" "${a[@]}" NV_EINSTELLUNGEN=1 NV_EINST_ZU=$seite NV_MODELLE=demo
    n=$((n + 1))
  done
  shot 40-einst-sprache "$CFG" "${a[@]}" NV_EINSTELLUNGEN=1 NV_EINST_ZU=sprache
  shot 41-einst-ki-an "$CFG" "${a[@]}" NV_EINSTELLUNGEN=1 NV_EINST_ZU=ki NV_KI=an
  shot 42-einst-daten-alles "$CFG" "${a[@]}" NV_EINSTELLUNGEN=1 NV_EINST_ZU=daten NV_DATEN=alles
  shot 43-einst-mikrotest "$CFG" "${a[@]}" NV_EINSTELLUNGEN=1 NV_EINST_ZU=mikrofon NV_MIKROTEST=fertig
  # the setup assistant, each step
  n=60
  for schritt in willkommen bereiche modell mikrofon tastatur kuerzel ki probe fertig; do
    shot "$n-assistent-$schritt" "$NEU" NV_ASSISTENT=$schritt
    n=$((n + 1))
  done
done
if grep -i 'panicked' "$WORK"/ui-*.log; then echo "RED: the app panicked"; red=1; fi
exit $red
INNER
