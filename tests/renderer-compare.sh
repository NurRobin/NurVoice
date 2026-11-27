#!/usr/bin/env bash
# The app's sheets drawn by the software renderer against femtovg (OpenGL):
# one screenshot per sheet and renderer in a nested KWin, then a pixel diff.
# Writes the screenshots, a diff image per sheet (differing pixels in red over
# a faded femtovg shot) and report.txt to the folder given or $WORK/shots.
# Invisible: nested KWin, private D-Bus, test daemon with the protocol stub;
# motion off (reduce_motion) so no animation lands in a shot.
# Usage: tests/renderer-compare.sh [out-dir]
#   red: a sheet with more than RC_MAX_SOLID (50) pixels in patches of at
#   least 5x5 pixels that differ by more than RC_LEVEL (32 of 255) in some
#   channel. Glyph edges, text set half a pixel apart and 1 px lines, where
#   the two renderers antialias differently, leave at most a few such pixels
#   (the heaviest strokes of big titles); a wrongly mixed colour on a button
#   or a sheet fills thousands (a disabled key mixed against black: 3690). Elements
#   thinner than 5 px (level bars) are only seen in the diff images (purple:
#   patches, red: any pixel above RC_LEVEL). The percentages are for orientation
#   NURVOICE_BIN=dir: the programs in dir instead of target/release
# Needs: cargo build --release -p nurvoiced -p nurvoice-ipc -p nurvoice-ui --bins; spectacle
set -euo pipefail
cd "$(dirname "$0")/.."
source tests/guard.sh
drop_gpu_lock
trap_signals
export GUARD=$PWD/tests/guard.sh PERF=$PWD/tests/perf.py LIB=$PWD/tests/perf-lib.sh FILL=$PWD/tests/perf-fill.py
export BIN=${NURVOICE_BIN:-$PWD/target/release} RC_MAX_SOLID=${RC_MAX_SOLID:-50} RC_LEVEL=${RC_LEVEL:-32}
for b in nurvoiced nurvoicectl nurvoice-ui fake-kbd asr-stub; do
  [ -x "$BIN/$b" ] || { echo "missing $BIN/$b (see Needs: above)"; exit 1; }
done
WORK=$(mktemp -d /tmp/nurvoice-rcmp.XXXXXX)
export WORK TAG=rcmp-${WORK##*.} OUT=${1:-$WORK/shots}
mkdir -p "$OUT"
trap 'rc=$?; if [ $rc -eq 0 ] && [ "$OUT" != "$WORK/shots" ]; then rm -rf "$WORK"; else echo "kept in $WORK"; fi' EXIT
printf 'notify = false\nsounds = false\nmic = "nv_perf_no_such_mic"\nui_language = "en"\nreduce_motion = true\n' >"$WORK/config.toml"

dbus-run-session -- bash <<'INNER'
set -euo pipefail
source "$GUARD"
source "$LIB"
trap_signals
PIDS=()
trap 'for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; end_jobs; end_bus_helpers' EXIT
nested_kwin 1400 900
test_kbd
export NURVOICE_ASR_BIN=$BIN/asr-stub
test_daemon "$WORK/config.toml"
python3 -I "$FILL" "$WORK/data/nurvoice.db" 40
first=$(ctl list 1 | python3 -c 'import json,sys; print(json.load(sys.stdin)[0]["id"])')
# name|environment of the app
sheets=(
  "list|"
  "list-dark|NV_DUNKEL=1"
  "detail|NV_OFFEN=$first"
  "conversation|NV_GESPRAECH=1"
  "assistant|NV_ASSISTENT=willkommen"
  "assistant-model|NV_ASSISTENT=modell"
)
for p in aufnahme mikrofon erkennung modelle ki klang anzeige dienst daten; do sheets+=("settings-$p|NV_EINSTELLUNGEN=1 NV_EINST_ZU=$p"); done
for s in "${sheets[@]}"; do
  name=${s%%|*}; extra=${s#*|}
  for r in femtovg software; do
    # shellcheck disable=SC2086
    ui_start env SLINT_BACKEND=winit-$r NV_GROESSE=1360x860 $extra
    sleep 3
    spectacle -b -n -f -o "$OUT/$name-$r.png" >/dev/null 2>&1
    for _ in $(seq 30); do [ -s "$OUT/$name-$r.png" ] && break; sleep 0.1; done
    kill "$U"; wait "$U" 2>/dev/null || true
    sleep 0.5
  done
done
python3 -I - "$OUT" "$RC_LEVEL" "$RC_MAX_SOLID" <<'PY'
import glob, os, sys
import numpy as np
from PIL import Image
out, level, max_solid = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
red = 0
lines = []
for f in sorted(glob.glob(os.path.join(out, "*-femtovg.png"))):
    name = os.path.basename(f)[: -len("-femtovg.png")]
    a = np.asarray(Image.open(f).convert("RGB")).astype(int)
    b = np.asarray(Image.open(os.path.join(out, name + "-software.png")).convert("RGB")).astype(int)
    if a.shape != b.shape:
        lines.append(f"{name:<24} size differs {a.shape} {b.shape}"); red = 1; continue
    d = np.abs(a - b).max(axis=2)
    pct = 100 * (d > level).mean()
    any_pct = 100 * (d > 8).mean()
    # erosion with a 5x5 square: what is left is a patch, not an edge
    m = d > level
    h, w = m.shape
    solid = m[2:-2, 2:-2].copy()
    for dy in range(-2, 3):
        for dx in range(-2, 3):
            solid &= m[2 + dy : h - 2 + dy, 2 + dx : w - 2 + dx]
    n = int(solid.sum())
    flag = "RED" if n > max_solid else "ok"
    red |= n > max_solid
    lines.append(f"{name:<24} {n:6d} px in 5x5 patches, {pct:6.3f} % above {level}, {any_pct:6.3f} % above 8, largest {d.max():3d}  {flag}")
    faded = (a * 0.25 + 191).astype(np.uint8)
    faded[d > level] = [230, 0, 0]
    faded[2:-2, 2:-2][solid] = [120, 0, 160]
    faded[(d > 8) & (d <= level)] = [250, 170, 0]
    Image.fromarray(faded).save(os.path.join(out, name + "-diff.png"))
open(os.path.join(out, "report.txt"), "w").write("\n".join(lines) + "\n")
print("\n".join(lines))
sys.exit(red)
PY
INNER
