#!/usr/bin/env bash
# The recording pill in an invisible nested KWin, with screenshots:
#  - holding the dictation chord shows a level that follows a tone ladder
#  - after release a yellow dot and three walking dots until the text is in the
#    clipboard, then COPIED with a green dot, then the pill is gone; after a
#    failed transcription it goes without COPIED
#  - memo and gespräch: visible the whole time, with a running time that moves
#  - every state checked by pixel probes in the screenshots: the LED's colour,
#    the newest bars, the dots of the word or the running time
#  - a fullscreen test window keeps the keyboard focus; clicks and keys on the
#    pill's spot reach that window (KWin fake input)
#  - a compositor restart during a memo: the pill comes back
#  - without layer shell (headless weston with XWayland, standing in for
#    GNOME) and in an X11 session (Xvfb): the pill is an X11 window while a
#    dictation runs and gone afterwards; the text reaches the clipboard
#    without wl-copy (xclip reads it back)
# Transcription is the protocol stub (NURVOICE_ASR_BIN), slowed down so the
# transcribing state can be photographed; no model, no GPU.
# Usage: tests/pill-check.sh [shot-dir]   (default /tmp/nv-pille-shots)
#   PILL_LANG=de: the pill's words in German (the checks are the same)
# Needs: cargo build --release -p nurvoiced -p nurvoice-ipc --bins && cargo build --release -p nurvoice-platform --example pill-probe
#        weston, Xvfb, xclip, xwininfo, ImageMagick (import)
set -euo pipefail
cd "$(dirname "$0")/.."
source tests/guard.sh
drop_gpu_lock
trap_signals
export GUARD=$PWD/tests/guard.sh
ROOT=$PWD
BIN=$ROOT/target/release
[ -x "$BIN/nurvoicectl" ] || { echo "missing $BIN/nurvoicectl (cargo build --release -p nurvoice-ipc --bins)"; exit 1; }
SHOTS=${1:-/tmp/nv-pille-shots}
WORK=$(mktemp -d /tmp/nurvoice-pill.XXXXXX)
# keyboard tag unique per run (the device filter matches substrings; the suffix has a fixed length)
TAG=pill-${WORK##*.}
SINK=nv_pill_sink_${WORK##*.}
MIC=nv_pill_mic_${WORK##*.}
DESK=nv_pill_desk_${WORK##*.}
mkdir -p "$SHOTS"
rm -f "$SHOTS"/*.png "$SHOTS/levels.txt"
for b in nurvoiced fake-kbd asr-stub examples/pill-probe; do
  [ -x "$BIN/$b" ] || { echo "missing $BIN/$b (see Needs: above)"; exit 1; }
done
for t in weston weston-screenshooter Xvfb xclip xwininfo import; do
  command -v "$t" >/dev/null || { echo "missing $t (see Needs: above)"; exit 1; }
done

mods=()
cleanup() {
  rc=$?
  for m in "${mods[@]}"; do pactl unload-module "$m" 2>/dev/null || true; done
  if [ $rc -eq 0 ]; then rm -rf "$WORK"; else echo "logs kept in $WORK"; fi
}
trap cleanup EXIT
mods+=("$(pactl load-module module-null-sink sink_name=$SINK)")
mods+=("$(pactl load-module module-remap-source master=$SINK.monitor source_name=$MIC)")
mods+=("$(pactl load-module module-null-sink sink_name=$DESK)")
sleep 0.5

cat >"$WORK/config.toml" <<EOF
mic = "$MIC"
meeting_sink = "$DESK"
notify = false
snippet_paste = false
mic_denoise = false
mic_gain_db = 0
gpu_idle_threshold_pct = 0
memo_now_max_secs = 0
ui_language = "${PILL_LANG:-en}"
EOF

# 330 Hz in 3 s steps: silence, -3 dBFS, -34 dBFS, -15 dBFS, silence
python3 -I - "$WORK/ladder.wav" <<'PY'
import math, struct, sys, wave
rate, step = 48000, 3.0
levels = [None, -3, -34, -15, None]
w = wave.open(sys.argv[1], "wb"); w.setnchannels(1); w.setsampwidth(2); w.setframerate(rate)
frames = bytearray()
for db in levels:
    amp = 0 if db is None else 10 ** (db / 20)
    for i in range(int(rate * step)):
        frames += struct.pack("<h", int(32767 * amp * math.sin(2 * math.pi * 330 * i / rate)))
w.writeframes(bytes(frames))
# the same steps as files of their own, 4 s each: the hold test photographs
# each while it plays, however long a screenshot takes
for k, db in enumerate(levels):
    amp = 0 if db is None else 10 ** (db / 20)
    s = wave.open(sys.argv[1].replace("ladder", f"step-{k}"), "wb"); s.setnchannels(1); s.setsampwidth(2); s.setframerate(rate)
    s.writeframes(b"".join(struct.pack("<h", int(32767 * amp * math.sin(2 * math.pi * 330 * i / rate))) for i in range(rate * 4)))
PY

export ROOT BIN WORK SHOTS SINK DESK TAG
# The probe window's pixels around the pill (800x600 screen, pill 132x36 at the
# bottom centre, 56 px up, so x 334..466): what the left LED shows, the mean
# height of the three newest level bars, and the lit dots of the dot-matrix
# text in its left half (where the words start) and its right half (where a
# memo's running time stands)
cat >"$WORK/pill.py" <<'PY'
import sys
from PIL import Image
im = Image.open(sys.argv[1]).convert("RGB")
# the brightest pixel along the LED row: the dot at x 18
px = max((im.getpixel((x, 526)) for x in range(342, 362)), key=lambda p: p[0] + p[1])
# "red" is the app's orange (#ff5500) while recording, "amber" its yellow
# (#ffc300) while transcribing, "green" (#00a35c) once the text arrived
ref = {"red": (255, 85, 0), "amber": (255, 195, 0), "green": (0, 163, 92), "none": (176, 200, 216), "black": (0, 0, 0)}
dot = min(ref, key=lambda k: sum((a - b) ** 2 for a, b in zip(px, ref[k])))
heights = []
for k in range(11, 14):
    x = 368 + k * 6 + 2
    heights.append(sum(1 for y in range(512, 541) if min(im.getpixel((x, y))) > 200))
bright = lambda x0, x1: sum(1 for x in range(x0, x1) for y in range(514, 539) if min(im.getpixel((x, y))) > 130)
print(dot, round(sum(heights) / len(heights), 1), bright(368, 412), bright(418, 458))
PY
# whether two shots differ between x0 and x1 in the pill: the walking dots
# (388..438) or the running time (418..460)
cat >"$WORK/differs.py" <<'PY'
import sys
from PIL import Image
x0, x1 = int(sys.argv[1]), int(sys.argv[2])
a, b = (Image.open(f).convert("RGB").crop((x0, 512, x1, 541)) for f in sys.argv[3:5])
print("moved" if list(a.getdata()) != list(b.getdata()) else "same")
PY

test_session bash <<'INNER'
set -euo pipefail
source "$GUARD"
trap_signals
PIDS=()
teardown() {
  for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done
  sleep 0.3
  for p in "${PIDS[@]}"; do kill -9 "$p" 2>/dev/null || true; done
  end_jobs
  end_bus_helpers
}
trap teardown EXIT
fail() { echo "FAIL: $*"; echo "--- daemon log ---"; cat "$WORK/daemon.log"; echo "--- probe ---"; cat "$WORK/probe.log"; exit 1; }
pass() { echo "PASS: $*"; }
# nurvoicectl against the daemon whose archive folder is $CTLDIR (the socket follows from it)
CTLDIR=$WORK/data
ctl() { NURVOICE_DATA_DIR="$CTLDIR" "$BIN/nurvoicectl" "$@"; }
SOCK=nv-pill-$$

start_kwin() {
  kwin_wayland --virtual --no-lockscreen --socket "$1" --width 800 --height 600 >>"$WORK/kwin.log" 2>&1 &
  KWIN=$!
  PIDS+=("$KWIN")
  # under load the nested KWin needs well over 5 s for its socket
  for _ in $(seq 300); do [ -S "$XDG_RUNTIME_DIR/$1" ] && break; sleep 0.1; done
  [ -S "$XDG_RUNTIME_DIR/$1" ] || fail "nested KWin did not create its socket"
  sleep 1
}
start_probe() {
  "$BIN/examples/pill-probe" window >>"$WORK/probe.log" 2>&1 &
  PROBE=$!
  PIDS+=("$PROBE")
  for _ in $(seq 150); do [ "$(grep -c "keyboard enter" "$WORK/probe.log")" -ge "$1" ] && break; sleep 0.1; done
  [ "$(grep -c "keyboard enter" "$WORK/probe.log")" -ge "$1" ] || fail "test window has no keyboard focus"
  # the first fake-input click after a window appears only moves the pointer
  "$BIN/examples/pill-probe" click 100 100
  sleep 0.3
}
start_kwin "$SOCK"
export WAYLAND_DISPLAY=$SOCK DISPLAY=
touch "$WORK/probe.log"
start_probe 1

coproc KBD { "$BIN/fake-kbd" "$TAG"; }
PIDS+=("$KBD_PID")
read -r _ <&"${KBD[0]}"
kbd() { echo "$*" >&"${KBD[1]}"; }

RUST_LOG=info,nurvoice_platform::linux::overlay=debug NURVOICE_ASR_BIN="$BIN/asr-stub" \
  NURVOICE_STUB_DELAY_MS=4000 NURVOICE_STUB_FAIL_IF="$WORK/fail" \
  NURVOICE_DATA_DIR="$WORK/data" NURVOICE_CONFIG="$WORK/config.toml" NURVOICE_DEVICE_FILTER="NurVoice selftest kbd $TAG" \
  "$BIN/nurvoiced" >"$WORK/daemon.log" 2>&1 &
D=$!
PIDS+=("$D")
for _ in $(seq 300); do grep -q "nurvoiced ready" "$WORK/daemon.log" && break; sleep 0.1; done
grep -q "nurvoiced ready" "$WORK/daemon.log" || fail "daemon did not start"
sleep 0.3
kbd "grabbed?"; read -r g <&"${KBD[0]}"; [ "$g" = grabbed ] || fail "test keyboard not grabbed"

n=0
shot() {
  n=$((n + 1))
  local f; f=$(printf "%s/%02d-%s.png" "$SHOTS" "$n" "$1")
  spectacle -b -n -f -o "$f" >/dev/null 2>&1
  for _ in $(seq 30); do [ -s "$f" ] && break; sleep 0.1; done
  local r; r=$(python3 -I "$WORK/pill.py" "$f")
  echo "$(basename "$f") $r" >>"$SHOTS/levels.txt"
  LAST=$r
}
dot() { echo "${LAST%% *}"; }
# the daemon's connections to the nested compositor (unix sockets whose peer is KWin's listening socket)
wl_conns() {
  ss -xpn | python3 -I -c '
import sys
path, pid = sys.argv[1], "pid=%s," % sys.argv[2]
rows = [l.split() for l in sys.stdin if l.startswith("u_str")]
server = {r[7] for r in rows if r[4] == path}
print(sum(1 for r in rows if pid in " ".join(r[8:]) and r[5] in server))
' "$XDG_RUNTIME_DIR/$SOCK" "$D"
}
bars() { cut -d" " -f2 <<<"$LAST"; }
text_left() { cut -d" " -f3 <<<"$LAST"; }
text_right() { cut -d" " -f4 <<<"$LAST"; }
# overlay states logged since line $1 of the daemon log
states_since() { tail -n +"$(($1 + 1))" "$WORK/daemon.log" | grep -oE "overlay: (recording|memo|transcribing|pasted|copied|hidden)\b" | cut -d" " -f2 | tr '\n' ' ' | sed 's/ $//'; }
mark() { wc -l <"$WORK/daemon.log"; }
at() { python3 -c 'import sys,time; time.sleep(max(0, float(sys.argv[1]) - time.time()))' "$1"; }
wait_state() {
  for _ in $(seq 60); do [[ "$(states_since "$1")" == *"$2" ]] && return 0; sleep 0.1; done
  return 1
}
std_down() { kbd down ctrl; kbd down meta; }
std_up() { kbd up meta; kbd up ctrl; }

shot idle
[ "$(dot)" = none ] || fail "pill visible before anything happened"
C0=$(wl_conns)

# 1) hold ctrl+meta+space through the ladder, one screenshot per step
m=$(mark)
echo -n "" | wl-copy
std_down; kbd down space
sleep 0.3
declare -A LV
for step in 0:silence 1:loud 2:quiet 3:mid 4:silence2; do
  pw-play --target "$SINK" "$WORK/step-${step%%:*}.wav" &
  PLAY=$!
  # the three newest bars (0.18 s) are this step's
  sleep 1.6
  shot "hold-${step##*:}"
  [ "$(dot)" = red ] || fail "no red dot while holding (${step##*:}): $LAST"
  LV[${step##*:}]=$(bars)
  [ "${step##*:}" = silence2 ] && C1=$(wl_conns)
  wait "$PLAY"
done
echo "bar heights: silence ${LV[silence]}, -3 dB ${LV[loud]}, -34 dB ${LV[quiet]}, -15 dB ${LV[mid]}, silence ${LV[silence2]}"
python3 -c '
import sys
s, loud, quiet, mid, s2 = map(float, sys.argv[1:])
assert s <= 1 and s2 <= 1, "bars during silence"
assert loud > mid + 2 > quiet + 4, "bars do not follow the level"
assert quiet >= 2, "quiet tone invisible"
' "${LV[silence]}" "${LV[loud]}" "${LV[quiet]}" "${LV[mid]}" "${LV[silence2]}" || fail "level does not follow the tone"
pass "holding: red dot, level follows the tone (-3 dB ${LV[loud]} px > -15 dB ${LV[mid]} px > -34 dB ${LV[quiet]} px > silence ${LV[silence]} px)"

# 2) release: a yellow dot and three walking dots until the text is in the
# clipboard, then COPIED with a green dot for a moment, then gone
kbd up space; std_up
sleep 0.4
shot transcribing
[ "$(dot)" = amber ] || fail "no transcribing state after release: $LAST"
# a step is 300 ms; a screenshot may take longer, so up to four tries
# (a screenshot can take a multiple of the step: the pauses differ)
walked=same
for i in 1 2 3 4; do
  shot "transcribing-step$i"
  [ "$(dot)" = amber ] || break
  walked=$(python3 -I "$WORK/differs.py" 388 438 "$SHOTS"/*-transcribing.png "$SHOTS"/*-transcribing-step$i.png)
  [ "$walked" = moved ] && break
  sleep "0.$((i * 13))"
done
[ "$walked" = moved ] || fail "the dots do not walk: $LAST"
[ -z "$(wl-paste -n 2>/dev/null || true)" ] || fail "text in the clipboard while still transcribing"
for _ in $(seq 200); do [[ "$(states_since "$m")" == *copied* ]] && break; sleep 0.02; done
shot copied
[ "$(dot)" = green ] || fail "no green dot once the text arrived: $LAST ($(states_since "$m"))"
[ "$(text_left)" -gt 20 ] || fail "no word with the green dot: $LAST"
clip=$(wl-paste -n 2>/dev/null || true)
[[ "$clip" == stub:* ]] || fail "dictation not in the clipboard: $clip"
wait_state "$m" hidden || fail "pill not hidden after the text arrived: $(states_since "$m")"
shot done
[ "$(dot)" = none ] || fail "pill still visible after the text arrived: $LAST"
[ "$(states_since "$m")" = "recording transcribing copied hidden" ] || fail "states: $(states_since "$m")"
pass "release: a yellow dot and three walking dots until the text is in the clipboard ($clip), COPIED with a green dot, then hidden"
sleep 0.3
C2=$(wl_conns)
[ "$C0 $C1 $C2" = "0 1 0" ] || fail "connections to the compositor before/shown/hidden: $C0 $C1 $C2"
pass "hidden: no Wayland connection (before 0, shown 1, hidden again 0)"

# 3) the same with a failing transcription
touch "$WORK/fail"
m=$(mark)
std_down; kbd down space
pw-play --target "$SINK" "$WORK/ladder.wav" &
PLAY=$!
sleep 4.5
kbd up space; std_up
kill "$PLAY" 2>/dev/null || true
sleep 0.4
shot failing
[ "$(dot)" = amber ] || fail "no transcribing state before the error: $LAST"
for _ in $(seq 60); do grep -q "dictation .*stub: failed on request" "$WORK/daemon.log" && break; sleep 0.1; done
grep -q "dictation .*stub: failed on request" "$WORK/daemon.log" || fail "the stub did not fail"
wait_state "$m" hidden || fail "pill not hidden after the error: $(states_since "$m")"
shot failed
[ "$(dot)" = none ] || fail "pill still visible after the error: $LAST"
[ "$(states_since "$m")" = "recording transcribing hidden" ] || fail "states: $(states_since "$m")"
rm -f "$WORK/fail"
pass "error: transcribing until the transcription failed, then hidden"

# 4) memo (double tap), 20 s, with clicks and a key on the pill's spot
status() { ctl status | python3 -c 'import json,sys; print(str(json.load(sys.stdin)[sys.argv[1]]).lower())' "$1"; }
m=$(mark)
# at a human pace (taps of 120 ms, 180 ms apart), so the first tap's pill is on screen
std_down; kbd down space; kbd sleep 120; kbd up space; kbd sleep 180; kbd down space; kbd sleep 120; kbd up space; std_up
sleep 0.5
[ "$(status long_recording)" = true ] || fail "double tap did not start a memo"
pw-play --target "$SINK" "$WORK/ladder.wav" &
PLAY=$!
clicks0=$(grep -c "button 400 526 pressed" "$WORK/probe.log" || true)
for i in 1 2 3 4 5; do
  sleep 3
  shot "memo-$i"
  [ "$(dot)" = red ] || fail "memo pill gone after $((i * 3)) s: $LAST"
  [ "$(text_right)" -gt 15 ] || fail "no running time in the memo pill after $((i * 3)) s: $LAST"
  "$BIN/examples/pill-probe" click 400 526
done
[ "$(python3 -I "$WORK/differs.py" 418 460 "$SHOTS"/*-memo-1.png "$SHOTS"/*-memo-2.png)" = moved ] || fail "the memo's running time stands still"
"$BIN/examples/pill-probe" key 30
sleep 3
wait "$PLAY" || true
std_down; kbd down space; kbd up space; std_up
wait_state "$m" hidden || fail "pill not hidden after the memo: $(states_since "$m")"
# the first tap starts a dictation that the second one drops; its pill stays
# and becomes the memo's, it does not blink off in between
[ "$(states_since "$m")" = "recording memo hidden" ] || fail "memo states: $(states_since "$m")"
pass "memo: running time on the right of the pill, it moves on (memo-1 against memo-2)"
shot memo-stopped
[ "$(dot)" = none ] || fail "pill visible after the memo: $LAST"
pass "memo: pill visible the whole $((5 * 3 + 3)) s, states: recording memo hidden (no blink at the double tap)"

clicks=$(( $(grep -c "button 400 526 pressed" "$WORK/probe.log") - clicks0 ))
[ "$clicks" = 5 ] || fail "only $clicks of 5 clicks on the pill reached the window below"
grep -q "key 30 pressed" "$WORK/probe.log" || fail "key did not reach the focused window"
if grep -q "keyboard leave" "$WORK/probe.log"; then fail "the test window lost the keyboard focus"; fi
pass "focus: the window below kept the keyboard focus, got the key and all 5 clicks on the pill"

# 5) gespräch (ctrl+meta+alt+space): mic level shown the whole time
m=$(mark)
gespraech() { std_down; kbd down alt; kbd down space; kbd up space; kbd up alt; std_up; }
gespraech
sleep 0.5
[ "$(status meeting_recording)" = true ] || fail "no gespräch"
pw-play --target "$SINK" "$WORK/ladder.wav" &
PLAY=$!
for i in 1 2 3; do
  sleep 4
  shot "gespraech-$i"
  [ "$(dot)" = red ] || fail "gespräch pill gone after $((i * 4)) s: $LAST"
done
wait "$PLAY" || true
gespraech
wait_state "$m" hidden || fail "pill not hidden after the gespräch: $(states_since "$m")"
[ "$(states_since "$m")" = "memo hidden" ] || fail "gespräch states: $(states_since "$m")"
pass "gespräch: pill visible the whole time, states: memo hidden"

# 6) the compositor goes away during a memo and comes back: so does the pill
m=$(mark)
std_down; kbd down space; kbd up space; kbd down space; kbd up space; std_up
sleep 1
kill "$KWIN"; wait "$KWIN" 2>/dev/null || true
sleep 1
start_kwin "$SOCK"
start_probe 2
for _ in $(seq 100); do [ "$(states_since "$m" | grep -o memo | wc -l)" -ge 2 ] && break; sleep 0.1; done
[ "$(states_since "$m" | grep -o memo | wc -l)" -ge 2 ] || fail "pill not back after the compositor restart: $(states_since "$m")"
sleep 0.5
shot memo-after-kwin-restart
[ "$(dot)" = red ] || fail "no pill after the compositor restart: $LAST"
std_down; kbd down space; kbd up space; std_up
wait_state "$m" hidden || fail "pill not hidden after the memo"
grep "overlay: .*showing it again" "$WORK/daemon.log" | tail -1 | sed 's/^/  /'
pass "compositor restart during a memo: the pill comes back"

overlay_kind() { ctl status | python3 -c 'import json,sys; print(json.load(sys.stdin).get("overlay"))'; }
[ "$(overlay_kind)" = layer_shell ] || fail "status overlay: $(overlay_kind), want layer_shell"
pass "status names the indicator: layer_shell"

echo "--- overlay log ---"; grep "overlay" "$WORK/daemon.log"
INNER

# 7) no layer shell: a headless weston (no wlr layer shell, like GNOME's
# mutter) with XWayland, then a bare X server. A daemon of its own each time.
test_session bash <<'FALLBACK'
set -euo pipefail
source "$GUARD"
trap_signals
PIDS=()
teardown() {
  for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done
  sleep 0.3
  for p in "${PIDS[@]}"; do kill -9 "$p" 2>/dev/null || true; done
  end_jobs
  end_bus_helpers
}
trap teardown EXIT
fail() { echo "FAIL: $*"; echo "--- daemon log ---"; cat "$WORK/daemon-fb.log" 2>/dev/null; exit 1; }
pass() { echo "PASS: $*"; }
# nurvoicectl against the daemon whose archive folder is $CTLDIR (the socket follows from it)
CTLDIR=$WORK/data-fb
ctl() { NURVOICE_DATA_DIR="$CTLDIR" "$BIN/nurvoicectl" "$@"; }
TAG2=pfb-${WORK##*.}
coproc KBD { "$BIN/fake-kbd" "$TAG2"; }
PIDS+=("$KBD_PID")
read -r _ <&"${KBD[0]}"
kbd() { echo "$*" >&"${KBD[1]}"; }
status_of() { ctl status | python3 -c 'import json,sys; print(json.load(sys.stdin).get(sys.argv[1]))' "$1"; }
states_since() { tail -n +"$(($1 + 1))" "$WORK/daemon-fb.log" | grep -oE "overlay: (recording|memo|transcribing|pasted|copied|hidden)\b" | cut -d" " -f2 | tr '\n' ' ' | sed 's/ $//'; }
pill_windows() { xwininfo -root -tree 2>/dev/null | grep -c '"nurvoice-indicator"' || true; }
n=20
shot() { # name: screenshot of the whole screen, then the dot under the pill
  n=$((n + 1))
  local f; f=$(printf "%s/%02d-%s.png" "$SHOTS" "$n" "$1")
  if [ "$SHOOT" = weston ]; then
    rm -f "$WORK"/shot/wayland-screenshot-*.png
    (cd "$WORK/shot" && weston-screenshooter >/dev/null 2>&1)
    for _ in $(seq 30); do ls "$WORK"/shot/wayland-screenshot-*.png >/dev/null 2>&1 && break; sleep 0.1; done
    mv "$WORK"/shot/wayland-screenshot-*.png "$f"
  else
    import -window root "$f"
  fi
  LAST=$(python3 -I "$WORK/pill.py" "$f")
  echo "$(basename "$f") $LAST" >>"$SHOTS/levels.txt"
}
dot() { echo "${LAST%% *}"; }

# one dictation with the pill and the clipboard checked; $1 names the desktop
dictation() {
  local where=$1 m clip
  PATH=${DAEMON_PATH:-$PATH} "$BIN/nurvoiced" >"$WORK/daemon-fb.log" 2>&1 &
  D=$!
  PIDS+=("$D")
  for _ in $(seq 300); do grep -q "nurvoiced ready" "$WORK/daemon-fb.log" && break; sleep 0.1; done
  grep -q "nurvoiced ready" "$WORK/daemon-fb.log" || fail "$where: daemon did not start"
  for _ in $(seq 30); do [ "$(status_of overlay)" = x11 ] && break; sleep 0.1; done
  [ "$(status_of overlay)" = x11 ] || fail "$where: status overlay $(status_of overlay), want x11"
  shot "$where-idle"
  [ "$(pill_windows)" = 0 ] || fail "$where: pill window before anything happened"
  m=$(wc -l <"$WORK/daemon-fb.log")
  kbd down ctrl; kbd down meta; kbd down space
  pw-play --target "$SINK" "$WORK/ladder.wav" &
  PLAY=$!
  sleep 4.5
  shot "$where-hold"
  [ "$(dot)" = red ] || fail "$where: no red dot while holding: $LAST"
  [ "$(pill_windows)" = 1 ] || fail "$where: no pill window while holding"
  kbd up space; kbd up meta; kbd up ctrl
  kill "$PLAY" 2>/dev/null || true
  sleep 0.4
  shot "$where-transcribing"
  [ "$(dot)" = amber ] || fail "$where: no transcribing state after release: $LAST"
  for _ in $(seq 100); do clip=$(timeout 2 xclip -o -selection clipboard 2>/dev/null || true); [ -n "$clip" ] && break; sleep 0.1; done
  [[ "$clip" == stub:* ]] || fail "$where: dictation not in the clipboard: '$clip'"
  for _ in $(seq 60); do [[ "$(states_since "$m")" == *hidden ]] && break; sleep 0.1; done
  [ "$(states_since "$m")" = "recording transcribing copied hidden" ] || fail "$where: states: $(states_since "$m")"
  shot "$where-done"
  case "$(dot)" in red | amber) fail "$where: pill still visible after the text arrived: $LAST" ;; esac
  [ "$(pill_windows)" = 0 ] || fail "$where: pill window left after the text arrived"
  kill "$D"; wait "$D" 2>/dev/null || true
  echo "  clipboard (xclip): $clip"
}

mkdir -p "$WORK/shot" "$WORK/nopath"
export RUST_LOG=info,nurvoice_platform::linux::overlay=debug NURVOICE_ASR_BIN="$BIN/asr-stub" NURVOICE_STUB_DELAY_MS=2500 \
  NURVOICE_DATA_DIR="$WORK/data-fb" NURVOICE_CONFIG="$WORK/config.toml" NURVOICE_DEVICE_FILTER="NurVoice selftest kbd $TAG2"

# 7a) weston: no layer shell, XWayland; wl-copy is not on PATH for the daemon
WSOCK=nv-pfb-$$
weston --backend=headless --renderer=pixman --xwayland --debug --socket="$WSOCK" --width=800 --height=600 --idle-time=0 \
  >"$WORK/weston.log" 2>&1 &
PIDS+=("$!")
for _ in $(seq 100); do grep -q "xserver listening on display" "$WORK/weston.log" && break; sleep 0.1; done
XD=$(grep -o "xserver listening on display :[0-9]*" "$WORK/weston.log" | grep -o ":[0-9]*$") || fail "weston started no XWayland"
export WAYLAND_DISPLAY=$WSOCK DISPLAY=$XD SHOOT=weston
DAEMON_PATH=$WORK/nopath dictation weston
grep -q "overlay: shown as an X11 window (no layer shell)" "$WORK/daemon-fb.log" || fail "weston: no X11 fallback in the log"
pass "weston without layer shell: the pill is an X11 window (XWayland) while dictating and gone afterwards; status overlay x11; text in the clipboard without wl-copy"

# 7b) an X11 session: Xvfb, no Wayland at all
XVFB=:$((90 + $$ % 100))
# without RandR: Xvfb 26 reports a monitor of 1280x1024 whatever the screen's size
Xvfb "$XVFB" -screen 0 800x600x24 -extension RANDR -nolisten tcp >"$WORK/xvfb.log" 2>&1 &
PIDS+=("$!")
for _ in $(seq 50); do xwininfo -root -display "$XVFB" >/dev/null 2>&1 && break; sleep 0.1; done
export WAYLAND_DISPLAY= DISPLAY=$XVFB SHOOT=x11
DAEMON_PATH= dictation xvfb
pass "X11 session (Xvfb): the pill is an X11 window while dictating and gone afterwards; status overlay x11; text in the clipboard (xclip)"
FALLBACK

# one strip: the pill area of every screenshot, labelled
python3 -I - "$SHOTS" <<'PY'
import glob, os, sys
from PIL import Image, ImageDraw
files = sorted(glob.glob(os.path.join(sys.argv[1], "[0-9][0-9]-*.png")))
tiles = []
for f in files:
    im = Image.open(f).convert("RGB").crop((300, 490, 500, 562)).resize((400, 144))
    tile = Image.new("RGB", (400, 168), (32, 32, 36))
    tile.paste(im, (0, 0))
    ImageDraw.Draw(tile).text((8, 150), os.path.basename(f)[:-4], fill=(235, 235, 235))
    tiles.append(tile)
cols = 4
rows = (len(tiles) + cols - 1) // cols
sheet = Image.new("RGB", (cols * 404, rows * 172), (20, 20, 24))
for i, t in enumerate(tiles):
    sheet.paste(t, ((i % cols) * 404, (i // cols) * 172))
sheet.save(os.path.join(sys.argv[1], "sequence.png"))
print("strip:", os.path.join(sys.argv[1], "sequence.png"), f"({len(tiles)} shots)")
PY
cat "$SHOTS/levels.txt"
