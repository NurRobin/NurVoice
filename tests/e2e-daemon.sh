#!/usr/bin/env bash
# End-to-end test of nurvoiced that leaves the real desktop alone:
#  - private D-Bus session (no notifications, own bus name)
#  - invisible nested KWin for the clipboard (wl-copy/wl-paste)
#  - virtual test keyboard only (udev rule hides it from the real KWin)
#  - virtual microphone fed from a null sink via pw-play (real mic untouched)
#  - feedback sounds go to the null sink a gespräch records (never the speakers)
#  - throwaway archive in a temp dir
# Usage: tests/e2e-daemon.sh [voice-dir]
#   voice-dir (or NURVOICE_VOICE_DIR): wav/s00.wav ... spoken sentences, by default
#   the synthetic set in tests/voice; its e2e.env names locale and expected words
#   NURVOICE_ASR_VARIANT=cpu tests/e2e-daemon.sh   forces one build of the
#   transcription child (target/release/nurvoice-asr-<variant>, from
#   scripts/build-asr.sh); waits for transcripts then last 8x longer (E2E_WAIT)
set -euo pipefail
cd "$(dirname "$0")/.."
source tests/guard.sh
drop_gpu_lock
trap_signals
export GUARD=$PWD/tests/guard.sh
ROOT=$PWD
ST=${1:-${NURVOICE_VOICE_DIR:-$ROOT/tests/voice}}
[ -f "$ST/wav/s04.wav" ] || { echo "no voice set in $ST (wav/s04.wav missing)"; exit 1; }
# defaults fit German recordings of the sentences the test was first written
# for; a set's e2e.env overrides them
ASR_LOCALE='de_DE.UTF-8' WORD_SHORT='reconnectet der Client' WORDS_SHORT_PARAKEET='Client sauber' WORD_SNIPPET='runterfahren' WORD_MEMO='Feature-Flag'
ONSET_CLIPS=''   # step 5d: clips to check, e.g. 's01 s05'; empty: every wav/sNN.wav of the set
if [ -f "$ST/e2e.env" ]; then . "$ST/e2e.env"; fi
BIN=$ROOT/target/release
WORK=$(mktemp -d /tmp/nurvoice-e2e.XXXXXX)
# device and socket names unique per run (the device filter matches substrings; the suffix has a fixed length)
TAG=e2e-${WORK##*.}
SINK=nv_e2e_sink_${WORK##*.}
MIC=nv_e2e_mic_${WORK##*.}
DESK=nv_e2e_desk_${WORK##*.}   # stands in for the desktop output a gespräch records
if [ "${NURVOICE_ASR_VARIANT:-}" = cpu ]; then W=${E2E_WAIT:-8}; else W=${E2E_WAIT:-1}; fi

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

cat > "$WORK/config.toml" <<EOF
mic = "$MIC"
notify = false
dbus = true
unload_after_secs = 8
gpu_idle_threshold_pct = 0   # GPU never counts as idle: long memos must wait
gpu_poll_secs = 1
memo_now_max_secs = 3   # s07 is longer and queues; a 1.5 s memo runs at once
snippet_paste = true    # the paste keyboard is renamed below so the real KWin ignores it
paste_keys = "ctrl+shift+v"
EOF

# first run (steps 1-6): an older config that spells out the old hotkeys, which
# must keep working; second run (step 7): no hotkey lines, the standard family
# each daemon has its own note folder in $WORK, never the user's ~/NurVoice
cat "$WORK/config.toml" - >"$WORK/config-std.toml" <<EOF
meeting_sink = "$DESK"
vault_dir = "$WORK/vault2"
EOF
cat >>"$WORK/config.toml" <<EOF
hotkey_snippet = "ctrl+alt+space"
hotkey_memo = "ctrl+alt+shift+space"
vault_dir = "$WORK/vault"
EOF
# AI notes: the first daemon has a provider set up but not enabled, so the stub
# must never run; the second runs it through the GPU queue (gpu_queue = true,
# as for a local model): title and summary for every memo and gespräch
ai_section() {
  cat <<EOF
[ai]
enabled = $1
provider = "program"
command = "$BIN/ai-stub"
args = ["--envelope", "--model", "{model}"]
title_model = "haiku"
summary_model = "sonnet"
summary_min_words = 5
gpu_queue = true
EOF
}
ai_section false >>"$WORK/config.toml"
ai_section true >>"$WORK/config-std.toml"

export ROOT ST BIN WORK SINK DESK TAG W ASR_LOCALE WORD_SHORT WORDS_SHORT_PARAKEET WORD_SNIPPET WORD_MEMO ONSET_CLIPS
command -v ffmpeg >/dev/null || { echo "FAIL: ffmpeg is needed to read the archived opus audio"; exit 1; }
# own process group so leftover session helpers (portals) die with the test
dbus-run-session -- bash <<'INNER'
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
fail() { echo "FAIL: $*"; echo "--- daemon log ---"; cat "$WORK/daemon.log" "$WORK/daemon2.log" 2>/dev/null; exit 1; }
pass() { echo "PASS: $*"; }
BUS=(busctl --user --json=short call org.nurrobin.NurVoice /org/nurrobin/NurVoice org.nurrobin.NurVoice1)
# The feedback sounds play into $DESK, the sink a gespräch records as its
# desktop track (a sink that feeds the test microphone through a remap source
# drops capture data when a stream starts on it at the same moment, which no
# real microphone does). listen_desk records it, bursts lists the sounds in a
# recording: one line "start_ms duration_ms" per burst above -50 dBFS, gaps
# under 60 ms joined (the double latch of the gespräch is one sound).
# Waits until the recorder has written 0.3 s, so it surely runs before the next key.
listen_desk() {
  pw-record --target "$DESK" -P '{ stream.capture.sink=true }' --rate 48000 --channels 1 "$1" & LISTEN=$!
  for _ in $(seq 100); do [ "$(stat -c %s "$1" 2>/dev/null || echo 0)" -gt 28800 ] && break; sleep 0.05; done
  [ "$(stat -c %s "$1" 2>/dev/null || echo 0)" -gt 28800 ] || fail "recorder on $DESK did not start"
}
stop_listen() { sleep 0.5; kill -INT "$LISTEN"; wait "$LISTEN" 2>/dev/null || true; }
bursts() {
  ffmpeg -v quiet -i "$1" -f s16le -ac 1 -ar 16000 - | python3 -I -c '
import struct, sys, math
d = sys.stdin.buffer.read(); d = struct.unpack("<%dh" % (len(d) // 2), d)
win = 80
act = [i for i in range(0, len(d) - win + 1, win) if math.sqrt(sum(x * x for x in d[i:i + win]) / win) > 32768 * 10 ** (-50 / 20)]
segs = []
for i in act:
    if segs and i - segs[-1][1] <= 12 * win: segs[-1][1] = i
    else: segs.append([i, i])
for a, b in segs: print(a // 16, (b - a + win) // 16)
'
}

kwin_wayland --virtual --no-lockscreen --socket "nv-$TAG" --width 800 --height 600 >"$WORK/kwin.log" 2>&1 &
KWIN=$!
PIDS+=("$KWIN")
for _ in $(seq 300); do [ -S "$XDG_RUNTIME_DIR/nv-$TAG" ] && break; sleep 0.1; done
[ -S "$XDG_RUNTIME_DIR/nv-$TAG" ] || fail "nested KWin did not create its socket"
sleep 1
export WAYLAND_DISPLAY=nv-$TAG DISPLAY=
headless_check || fail "the test would reach the real desktop"

coproc KBD { "$BIN/fake-kbd" "$TAG"; }
PIDS+=("$KBD_PID")
read -r line <&"${KBD[0]}"; echo "fake keyboard: $line"
kbd() { echo "$*" >&"${KBD[1]}"; }

export RUST_LOG=info,nurvoice_platform::linux::overlay=debug   # the pill logs each state it shows
# the configs set no language: the daemon takes the system's, the one of the voice set
export LANG=$ASR_LOCALE LC_ALL= LC_MESSAGES= LANGUAGE=
NURVOICE_DATA_DIR="$WORK/data" NURVOICE_CONFIG="$WORK/config.toml" NURVOICE_DEVICE_FILTER="NurVoice selftest kbd $TAG" \
  NURVOICE_PASTE_NAME="NurVoice selftest paste $TAG" NURVOICE_SOUND_SINK="$DESK" NURVOICE_AI_STUB_LOG="$WORK/ai-off.log" \
  "$BIN/nurvoiced" >"$WORK/daemon.log" 2>&1 &
D=$!
PIDS+=("$D")
for _ in $(seq 300); do grep -q "nurvoiced ready" "$WORK/daemon.log" && break; sleep 0.1; done
grep -q "nurvoiced ready" "$WORK/daemon.log" || { cat "$WORK/daemon.log"; fail "daemon did not start"; }
sleep 0.3
kbd "grabbed?"; read -r g <&"${KBD[0]}"; [ "$g" = grabbed ] || fail "test keyboard not grabbed"
pass "daemon up, test keyboard grabbed"
hotkeys() { "${BUS[@]}" Status | python3 -c 'import json,sys; h=json.loads(json.load(sys.stdin)["data"][0]).get("hotkeys", {}); print(h.get("state"), h.get("count", h.get("device", "")))'; }
[ "$(hotkeys)" = "keyboards 1" ] || fail "status hotkeys: $(hotkeys)"
# what nurvoicectl status says about the desktop: grabbed keyboards, /dev/uinput, indicator
desk() { NURVOICE_DATA_DIR="$1" "$BIN/nurvoicectl" status | python3 -c 'import json,sys; s=json.load(sys.stdin); print(s.get("keyboards"), str(s.get("uinput")).lower(), s.get("overlay"))'; }
for _ in $(seq 20); do [ "$(desk "$WORK/data")" = "1 true layer_shell" ] && break; sleep 0.1; done
[ "$(desk "$WORK/data")" = "1 true layer_shell" ] || fail "nurvoicectl status: $(desk "$WORK/data"), want 1 true layer_shell"
grep -q "nurvoiced ready (model .*, language ${ASR_LOCALE:0:2}," "$WORK/daemon.log" || fail "language not taken from LANG=$ASR_LOCALE"
pass "status reports one grabbed keyboard, /dev/uinput writable and the pill as layer shell; recognition language from the system (${ASR_LOCALE:0:2})"

# overlay states the pill showed since line $2 of log $1 (tests/pill-check.sh has the pixels)
states_since() { tail -n +"$(($2 + 1))" "$1" | grep -oE "overlay: (recording|memo|transcribing|hidden)\b" | cut -d" " -f2 | tr '\n' ' ' | sed 's/ $//'; }
wait_states() {
  for _ in $(seq 30); do [[ "$(states_since "$1" "$2")" =~ $3 ]] && return 0; sleep 0.1; done
  echo "overlay states: $(states_since "$1" "$2")"; return 1
}

# records what the paste keyboard types (code:value per key event)
PASTE_DEV=$(command grep -lx "NurVoice selftest paste $TAG" /sys/class/input/event*/device/name | head -1 | cut -d/ -f5 || true)
PASTE_DEV=${PASTE_DEV:+/dev/input/$PASTE_DEV}
[ -n "$PASTE_DEV" ] || fail "paste keyboard missing"
python3 -I -c '
import struct, sys, select
f = open(sys.argv[1], "rb", buffering=0)
out = []
while select.select([f], [], [], 20)[0]:
    sec, usec, t, c, v = struct.unpack("llHHi", f.read(24))
    if t == 1:
        out.append(f"{c}:{v}")
        if len(out) == 6: break
print(" ".join(out))
' "$PASTE_DEV" >"$WORK/paste.log" 2>&1 &
PASTE_READER=$!

# 1) short dictation: Ctrl+Alt+Space, release Ctrl/Alt, keep Space while speaking
echo -n "" | wl-copy
OV=$(wc -l <"$WORK/daemon.log")
listen_desk "$WORK/sounds-snippet.wav"
kbd down ctrl; kbd down alt; kbd down space; kbd up ctrl; kbd up alt
sleep 0.3
pw-play --target "$SINK" "$ST/wav/s04.wav"
sleep 0.3
kbd up space
for _ in $(seq $((100 * W))); do clip=$(wl-paste -n 2>/dev/null || true); [ -n "$clip" ] && break; sleep 0.1; done
echo "clipboard: $clip"
[[ "${clip,,}" == *"${WORD_SHORT,,}"* ]] || fail "short dictation not in clipboard"
pass "short dictation -> clipboard"
wait_states "$WORK/daemon.log" "$OV" '^recording transcribing hidden$' || fail "pill states of the dictation"
pass "pill: recording while held, transcribing until the clipboard, then hidden"
stop_listen
b=$(bursts "$WORK/sounds-snippet.wav")
echo "sounds of the schnipsel (start ms, length ms):" $b
python3 -I -c '
import sys
b = [tuple(map(int, l.split())) for l in sys.argv[1].splitlines()]
assert len(b) == 3, b                        # start, stop, pasted
assert all(10 <= n <= 160 for _, n in b), b  # short clips, nothing hanging on
assert b[1][0] - b[0][0] > 400, b            # start at the press, stop at the release
' "$b" || fail "feedback sounds of the schnipsel: $b"
pass "schnipsel sounds: start, stop and pasted played, each short"
wait "$PASTE_READER" || true
# KEY_LEFTCTRL 29, KEY_LEFTSHIFT 42, KEY_V 47: pressed in order, released in reverse
[ "$(cat "$WORK/paste.log")" = "29:1 42:1 47:1 47:0 42:0 29:0" ] || fail "paste keys: $(cat "$WORK/paste.log")"
pass "schnipsel pasted with the configured keys"

# 2) long memo toggle; must stay queued because the GPU never counts as idle
OV=$(wc -l <"$WORK/daemon.log")
kbd down ctrl; kbd down alt; kbd down shift; kbd down space; kbd up space; kbd up shift; kbd up alt; kbd up ctrl
sleep 0.3
pw-play --target "$SINK" "$ST/wav/s07.wav"
sleep 0.3
kbd down ctrl; kbd down alt; kbd down shift; kbd down space; kbd up space; kbd up shift; kbd up alt; kbd up ctrl
sleep 4
list=$("${BUS[@]}" List u 10)
echo "list: $list"
echo "$list" | python3 -c '
import json,sys
rows=json.loads(json.load(sys.stdin)["data"][0])
kinds={r["kind"]:r for r in rows}
assert kinds["snippet"]["status"]=="done", "short not done"
assert kinds["memo"]["status"]=="queued", "memo not queued: "+kinds["memo"]["status"]
' || fail "archive state after memo"
pass "memo archived with audio and waits for idle GPU"
wait_states "$WORK/daemon.log" "$OV" '^memo hidden$' || fail "pill states of the memo"
pass "pill: shown the whole memo, hidden after it"

# 3) "transcribe now" bypasses the GPU wait
"${BUS[@]}" TranscribeNow x 0 >/dev/null
for _ in $(seq $((100 * W))); do
  st=$("${BUS[@]}" List u 10 | python3 -c 'import json,sys; r=json.loads(json.load(sys.stdin)["data"][0]); print([x for x in r if x["kind"]=="memo"][0]["status"])')
  [ "$st" = done ] && break; sleep 0.2
done
[ "$st" = done ] || fail "TranscribeNow did not transcribe the memo"
pass "TranscribeNow transcribed the queued memo"

# 3b) a memo below memo_now_max_secs skips the GPU wait
newest_memo() { "${BUS[@]}" List u 10 | python3 -c 'import json,sys; r=json.loads(json.load(sys.stdin)["data"][0]); m=max((x for x in r if x["kind"]=="memo"), key=lambda x: x["id"]); print(m["id"], m["status"])'; }
read -r prev_memo _ < <(newest_memo)
kbd down ctrl; kbd down alt; kbd down shift; kbd down space; kbd up space; kbd up shift; kbd up alt; kbd up ctrl
sleep 1.5
kbd down ctrl; kbd down alt; kbd down shift; kbd down space; kbd up space; kbd up shift; kbd up alt; kbd up ctrl
st=missing
for _ in $(seq $((100 * W))); do
  read -r mid st < <(newest_memo)
  [ "$mid" -gt "$prev_memo" ] || st=missing
  [ "$st" = done ] && break; sleep 0.2
done
[ "$st" = done ] || fail "short memo was not transcribed right away (status $st)"
pass "short memo transcribed without waiting for the GPU"
# nothing was played into the microphone: whatever Whisper makes of the silence is dropped
"${BUS[@]}" List u 10 | python3 -c '
import json,sys
r=json.loads(json.load(sys.stdin)["data"][0]); m=max((x for x in r if x["kind"]=="memo"), key=lambda x: x["id"])
assert m["text"]=="", m
' || fail "the silent memo got made-up text"
pass "a silent memo gets no made-up text"

# 3b2) a memo stopped right after its start is discarded like a tap, not saved empty
read -r prev_memo _ < <(newest_memo)
memo_key() { kbd down ctrl; kbd down alt; kbd down shift; kbd down space; kbd up space; kbd up shift; kbd up alt; kbd up ctrl; }
memo_key; kbd sleep 100; memo_key
for _ in $(seq 30); do grep -q "memo of [0-9]* ms discarded" "$WORK/daemon.log" && break; sleep 0.1; done
grep -q "memo of [0-9]* ms discarded" "$WORK/daemon.log" || fail "a memo of a tenth of a second was not discarded"
sleep 0.5
read -r mid _ < <(newest_memo)
[ "$mid" = "$prev_memo" ] || fail "the discarded memo was saved as $mid"
pass "a memo under 300 ms is discarded, not saved"

# 3a) AI notes are off: first words as title, status "off", the stub never ran
#     (the control loop marks "off" right after "done"; a busy disk delays that)
titles_off() { "${BUS[@]}" List u 10 | python3 -c '
import json,sys
rows=json.loads(json.load(sys.stdin)["data"][0])
memos=[r for r in rows if r["kind"]=="memo" and r["status"]=="done"]
assert memos, rows
for m in memos:
    assert m["ai_status"]=="off" and m["summary"] is None and m["ai_error"] is None, m
    # the silent memo of 3b has no text and so no title
    assert (m["title"] and m["text"].startswith(m["title"].rstrip("…"))) or (m["text"]=="" and m["title"] is None), m
assert any(m["text"] for m in memos), memos
snip=[r for r in rows if r["kind"]=="snippet"][0]
assert snip["ai_status"] is None and snip["title"], snip
'; }
for _ in $(seq 100); do titles_off 2>/dev/null && break; sleep 0.1; done
titles_off || fail "titles without AI"
[ ! -e "$WORK/ai-off.log" ] || fail "the AI program ran although AI is off: $(cat "$WORK/ai-off.log")"
if grep -q "AI notes on" "$WORK/daemon.log"; then fail "AI worker started although AI is off"; fi
if err=$("${BUS[@]}" Resummarize x "$mid" 2>&1); then fail "Resummarize worked with AI off"; fi
[[ "$err" == *"aus"* || "$err" == *"off"* ]] || fail "Resummarize error: $err"
pass "AI off: first words as title, no AI program started, Resummarize refused"

# 3c) the IPC socket is served by the same handler as D-Bus
pong=$(NURVOICE_DATA_DIR="$WORK/data" "$BIN/nurvoicectl" ping) || fail "nurvoicectl ping"
python3 -c 'import json,sys; p=json.loads(sys.argv[1]); assert p["pid"]==int(sys.argv[2]) and p["protocol"]==1, p' "$pong" "$D" \
  || fail "ping over the socket: $pong"
norm='import json,sys; print(json.dumps(json.loads(sys.stdin.read()), sort_keys=True))'
ctl() { NURVOICE_DATA_DIR="$WORK/data" "$BIN/nurvoicectl" "$@"; }
bus_json() { "${BUS[@]}" "$@" | python3 -c 'import json,sys; print(json.load(sys.stdin)["data"][0])' | python3 -c "$norm"; }
MID=$("${BUS[@]}" List u 10 | python3 -c 'import json,sys; r=json.loads(json.load(sys.stdin)["data"][0]); print([x for x in r if x["kind"]=="memo" and x["text"]][0]["id"])')   # the newest memo with words, not the silent one
for m in "Ping|ping" "List u 10|list 10" "Status|status" "Transcripts x $MID|transcripts $MID"; do
  via_bus=$(bus_json ${m%%|*}) || fail "D-Bus ${m%%|*}"
  via_sock=$(ctl ${m##*|} | python3 -c "$norm") || fail "nurvoicectl ${m##*|}"
  [ "$via_bus" = "$via_sock" ] || fail "${m%%|*} over the socket differs from D-Bus: $via_sock / $via_bus"
done
pass "IPC socket answers Ping, List, Status and Transcripts like D-Bus"

# 3d) note folder (a new archive has it on): the memo is a Markdown note with
#     its audio as Ogg Opus; an edit in the file comes back; the schnipsel is
#     only there once kept on request
note_for() { grep -rlx --include='*.md' "id: $2" "$1" 2>/dev/null | head -1; }
check_note() { # folder id kind; prints the note's path
  local n="" emb ogg probe
  for _ in $(seq 100); do n=$(note_for "$1" "$2"); [ -n "$n" ] && grep -qx "status: done" "$n" && break; sleep 0.1; done
  [ -n "$n" ] && grep -qx "status: done" "$n" || { echo "no finished note for $2 in $1: $(cat "$n" 2>/dev/null)"; return 1; }
  [[ "$(basename "$n")" =~ ^[0-9]{4}-[0-9]{2}-[0-9]{2}\ [0-9]{4}\ $3(\ [0-9]+)?\.md$ ]] || { echo "note name $n"; return 1; }
  [[ "$n" == "$1"/[0-9][0-9][0-9][0-9]/[0-9][0-9]/* ]] || { echo "note folder $n"; return 1; }
  grep -qx "type: $3" "$n" && grep -qx "## Transcript" "$n" && grep -qx "## Notes" "$n" || { echo "note content: $(cat "$n")"; return 1; }
  grep -q '!\[\[.*\.ogg\]\]' "$n" || { echo "no audio embedded: $(cat "$n")"; return 1; }
  while read -r emb; do
    ogg=$(find "$1/audio" -name "$emb" | head -1)
    [ -n "$ogg" ] || { echo "embedded $emb missing in $1/audio"; return 1; }
    probe=$(ffprobe -v error -show_entries format=format_name:stream=codec_name -of default=nw=1:nk=1 "$ogg" | tr '\n' ' ')
    [ "$probe" = "opus ogg " ] || { echo "audio $ogg: $probe"; return 1; }
  done < <(grep -o '!\[\[[^]]*\.ogg\]\]' "$n" | sed 's/^!\[\[//; s/\]\]$//')
  echo "$n"
}
NOTE=$(check_note "$WORK/vault" "$MID" memo) || fail "memo note: $NOTE"
"${BUS[@]}" List u 10 | python3 -c '
import json,sys
r=[x for x in json.loads(json.load(sys.stdin)["data"][0]) if x["id"]==int(sys.argv[1])][0]
note=open(sys.argv[2]).read()
assert "\n## Transcript\n\n"+r["text"]+"\n" in note, (r["text"], note)
' "$MID" "$NOTE" || fail "memo transcript in the note"
echo "--- note $(basename "$NOTE")"; cat "$NOTE"; echo "---"
pass "note folder: memo -> $(basename "$NOTE") with its audio (Ogg container, Opus, embedded)"
python3 - "$NOTE" <<'PY'
import sys
p = sys.argv[1]
s = open(p).read()
s = s.replace("tags: []\n", "tags:\n  - e2e\n").replace("## Notes\n", "## Notes\n\nAus dem Editor.\n")
s = s.replace("## Transcript\n\n", "## Transcript\n\nVon Hand: ", 1)
open(p, "w").write(s)
PY
edited() { ctl list 10 | python3 -c '
import json,sys
r=[x for x in json.load(sys.stdin) if x["id"]==int(sys.argv[1])][0]
assert r["tags"]==["e2e"] and r["user_notes"]=="Aus dem Editor." and r["text"].startswith("Von Hand: "), r' "$MID"; }
for _ in $(seq 100); do edited 2>/dev/null && break; sleep 0.1; done
edited || fail "the edit in the note did not come back"
ctl transcripts "$MID" | python3 -c 'import json,sys; t=json.load(sys.stdin); assert t[-1]["model"]=="manual" and len(t)==2, t' \
  || fail "the edited transcript is no version of its own"
for _ in $(seq 50); do grep -qx "versions: 2" "$NOTE" && break; sleep 0.1; done
grep -qx "versions: 2" "$NOTE" && grep -qx "model: manual" "$NOTE" || fail "note after the edit: $(cat "$NOTE")"
pass "note folder: tag, notes and transcript edited in the file come back (transcript as version 2, model manual)"
SNIP=$("${BUS[@]}" List u 10 | python3 -c 'import json,sys; r=json.loads(json.load(sys.stdin)["data"][0]); print([x for x in r if x["kind"]=="snippet"][0]["id"])')
[ -z "$(note_for "$WORK/vault" "$SNIP")" ] || fail "a schnipsel is in the note folder without asking"
kept=$(ctl keep "$SNIP") || fail "KeepAsNote"
kept=$(python3 -c 'import json,sys; print(json.loads(sys.argv[1]))' "$kept")
[ -f "$WORK/vault/$kept" ] && grep -qx "type: snippet" "$WORK/vault/$kept" || fail "kept schnipsel: $kept"
[ "$(note_for "$WORK/vault" "$SNIP")" = "$WORK/vault/$kept" ] || fail "kept schnipsel not found by id"
pass "note folder: schnipsel only on request (KeepAsNote -> $kept)"

# 3e) note folder from the app: kept twice is still one note; NurVoice.base; tags from the app
#     and from the file; the version chosen in the app is the one in the note;
#     the folder switched and moved while the daemon runs
again=$(python3 -c 'import json,sys; print(json.loads(sys.argv[1]))' "$(ctl keep "$SNIP")") || fail "KeepAsNote a second time"
[ "$again" = "$kept" ] || fail "kept twice: $again, first $kept"
[ "$(grep -rlx --include='*.md' "id: $SNIP" "$WORK/vault" | wc -l)" = 1 ] || fail "more than one note for the kept schnipsel"
ctl list 20 | python3 -c 'import json,sys; r=[x for x in json.load(sys.stdin) if x["id"]==int(sys.argv[1])][0]; assert r["note"]==sys.argv[2], r' "$SNIP" "$kept" \
  || fail "the list does not name the kept schnipsel's note"
pass "note folder: kept twice -> exactly one note for the schnipsel; the list names it"
[ -f "$WORK/vault/NurVoice.base" ] && grep -q "type: table" "$WORK/vault/NurVoice.base" || fail "NurVoice.base missing in a new note folder"
pass "note folder: a new folder holds NurVoice.base"
ctl tags "$MID" arbeit "#idee" arbeit || fail "SetTags"
for _ in $(seq 50); do grep -A3 -x "tags:" "$NOTE" | grep -qx "  - idee" && break; sleep 0.1; done
python3 -I - "$NOTE" <<'PY' || fail "tags from the app not in the note: $(cat "$NOTE")"
import sys
s = open(sys.argv[1]).read()
assert "\ntags:\n  - arbeit\n  - idee\nversions: " in s, s
PY
sed -i 's/^  - idee$/  - idee\n  - aus-der-datei/' "$NOTE"
tagged() { ctl list 20 | python3 -c 'import json,sys; r=[x for x in json.load(sys.stdin) if x["id"]==int(sys.argv[1])][0]; assert r["tags"]==["arbeit","idee","aus-der-datei"], r["tags"]' "$MID"; }
for _ in $(seq 100); do tagged 2>/dev/null && break; sleep 0.1; done
tagged || fail "a tag added in the file did not reach the list"
pass "tags: set in the app -> frontmatter (#, doubles dropped); added in the file -> the list's row"
FIRST_T=$(ctl transcripts "$MID" | python3 -c 'import json,sys; print(json.load(sys.stdin)[0]["id"])')
FIRST_TEXT=$(ctl transcripts "$MID" | python3 -c 'import json,sys; print(json.load(sys.stdin)[0]["text"].strip())')
ctl show "$MID" "$FIRST_T" || fail "ShowVersion"
shows_first() { python3 -I - "$NOTE" "$FIRST_TEXT" <<'PY'
import sys
s = open(sys.argv[1]).read()
assert "\n## Transcript\n\n" + sys.argv[2] + "\n" in s and "\nversions: 2\n" in s and "Von Hand: " not in s, s
PY
}
for _ in $(seq 50); do shows_first 2>/dev/null && break; sleep 0.1; done
shows_first || fail "the chosen version is not in the note"
ctl list 20 | python3 -c 'import json,sys; r=[x for x in json.load(sys.stdin) if x["id"]==int(sys.argv[1])][0]; assert r["shown_transcript"]==int(sys.argv[2]), r' "$MID" "$FIRST_T" \
  || fail "the list does not show the chosen version"
ctl transcripts "$MID" | python3 -c 'import json,sys; assert len(json.load(sys.stdin))==2' || fail "choosing a version made a new one"
MANUAL_T=$(ctl transcripts "$MID" | python3 -c 'import json,sys; print(json.load(sys.stdin)[1]["id"])')
ctl show "$MID" "$MANUAL_T" || fail "ShowVersion back"
for _ in $(seq 50); do grep -q "^Von Hand: " "$NOTE" && break; sleep 0.1; done
grep -q "^Von Hand: " "$NOTE" && grep -qx "versions: 2" "$NOTE" || fail "back to the hand-edited version: $(cat "$NOTE")"
pass "versions: the one chosen (ShowVersion) is the note's transcript and the list's text; versions stays 2"
vault_status() { ctl status | python3 -c 'import json,sys; v=json.load(sys.stdin)["vault"]; print(v["on"], v["dir"], v["audio"])'; }
[ "$(vault_status)" = "True $WORK/vault True" ] || fail "status vault: $(vault_status)"
ctl vault on "$WORK/vault-neu" || fail "SetVault to another place"
[ "$(vault_status)" = "True $WORK/vault-neu True" ] || fail "status after the move: $(vault_status)"
for _ in $(seq 100); do [ -n "$(note_for "$WORK/vault-neu" "$MID")" ] && [ -n "$(note_for "$WORK/vault-neu" "$SNIP")" ] && break; sleep 0.1; done
NOTE_NEU=$(note_for "$WORK/vault-neu" "$MID")
[ -n "$NOTE_NEU" ] && [ -n "$(note_for "$WORK/vault-neu" "$SNIP")" ] && [ -f "$WORK/vault-neu/NurVoice.base" ] \
  || fail "the new place was not filled: $(find "$WORK/vault-neu" -type f)"
grep -q "^Von Hand: " "$NOTE_NEU" && grep -qx "  - aus-der-datei" "$NOTE_NEU" || fail "note in the new place: $(cat "$NOTE_NEU")"
[ -n "$(find "$WORK/vault-neu/audio" -name "$(basename "$NOTE_NEU" .md).ogg")" ] || fail "no audio in the new place"
grep -q "nurvoiced ready" "$WORK/daemon.log" && [ "$(grep -c "nurvoiced ready" "$WORK/daemon.log")" = 1 ] || fail "the daemon restarted"
ctl tags "$MID" umgezogen || fail "SetTags after the move"
for _ in $(seq 50); do grep -qx "  - umgezogen" "$NOTE_NEU" && break; sleep 0.1; done
grep -qx "  - umgezogen" "$NOTE_NEU" && ! grep -qx "  - umgezogen" "$NOTE" || fail "after the move the old place got the change, or the new one did not"
ctl vault off || fail "SetVault off"
[ "$(vault_status)" = "False $WORK/vault-neu True" ] || fail "status off: $(vault_status)"
ctl keep "$SNIP" 2>/dev/null && fail "KeepAsNote while the folder is off"
ctl vault on "-" no-audio || fail "SetVault on without audio"
[ "$(vault_status)" = "True $WORK/vault-neu False" ] || fail "status without audio: $(vault_status)"
pass "note folder moved, off and on again while the daemon runs (one start): the new place is filled with notes, audio and NurVoice.base; changes go there"

# 4) re-transcribe the short dictation with other parameters -> second version
SID=$("${BUS[@]}" List u 10 | python3 -c 'import json,sys; r=json.loads(json.load(sys.stdin)["data"][0]); print([x for x in r if x["kind"]=="snippet"][0]["id"])')
"${BUS[@]}" Retranscribe xs "$SID" '{"beam_size":1,"vad_model":null}' >/dev/null
for _ in $(seq $((100 * W))); do
  n=$("${BUS[@]}" Transcripts x "$SID" | python3 -c 'import json,sys; print(len(json.loads(json.load(sys.stdin)["data"][0])))')
  [ "$n" -ge 2 ] && break; sleep 0.2
done
[ "$n" -ge 2 ] || fail "retranscription missing"
"${BUS[@]}" Transcripts x "$SID" | python3 -c '
import json,sys
for t in json.loads(json.load(sys.stdin)["data"][0]): print("  v%d beam=%s: %s" % (t["id"], t["params"]["beam_size"], t["text"]))'
pass "short dictation re-transcribed with other parameters (versions kept)"

# 4a) the same recording with Parakeet (ONNX through the catalog): a new
# version names its model, the status shows the model's abilities. The model
# comes through the catalog downloader into the real model directory (a no-op
# once it is there).
[ -x "$BIN/examples/fetch" ] || (cd "$ROOT" && cargo build --release -q -p nurvoice-models --example fetch)
"$BIN/examples/fetch" parakeet-v3-int8 silero-vad-onnx >"$WORK/fetch.log" 2>&1 || { cat "$WORK/fetch.log"; fail "parakeet download"; }
"${BUS[@]}" Retranscribe xs "$SID" '{"model":"parakeet-v3-int8"}' >/dev/null || fail "Retranscribe with a model"
for _ in $(seq $((150 * W))); do
  n=$("${BUS[@]}" Transcripts x "$SID" | python3 -c 'import json,sys; print(len(json.loads(json.load(sys.stdin)["data"][0])))')
  [ "$n" -ge 3 ] && break; sleep 0.2
done
[ "$n" -ge 3 ] || fail "parakeet version missing"
"${BUS[@]}" Transcripts x "$SID" | python3 -c '
import json,os,sys
t=json.loads(json.load(sys.stdin)["data"][0])[-1]
print("  v%d %s: %s" % (t["id"], t["model"], t["text"]))
assert t["model"]=="parakeet-v3-int8", t["model"]
assert all(w.lower() in t["text"].lower() for w in os.environ["WORDS_SHORT_PARAKEET"].split()), t["text"]
' || fail "parakeet did not recognise s04"
"${BUS[@]}" Status | python3 -c '
import json,sys
s=json.loads(json.load(sys.stdin)["data"][0])
assert s["asr_model"]=="parakeet-v3-int8", s
c=s["asr_caps"]
assert c["timestamps"] and not c["language_select"] and not c["beam"], c
' || fail "status after parakeet: $("${BUS[@]}" Status)"
grep -E "onnx: parakeet .* on (cuda|cpu)" "$WORK/daemon.log" | tail -1 | sed 's/^/  /'
pass "re-transcribed with Parakeet (catalog model, ONNX): s04 recognised, version and status name the model"

# 4b) every child so far is the build this machine (or NURVOICE_ASR_VARIANT) asks for
builds=$(grep -oE "nurvoice-asr (cpu|cuda|vulkan) build" "$WORK/daemon.log" | sort | uniq -c | tr -s ' ' | tr '\n' ';')
echo "  child builds started:$builds"
[ -n "$builds" ] || fail "no child announced its build"
if [ -n "${NURVOICE_ASR_VARIANT:-}" ] && grep -E "nurvoice-asr (cpu|cuda|vulkan) build" "$WORK/daemon.log" | grep -qv "nurvoice-asr $NURVOICE_ASR_VARIANT build"; then
  fail "a child other than nurvoice-asr-$NURVOICE_ASR_VARIANT ran: $builds"
fi
pass "transcription child build chosen as expected"

# 4c) GPU info names the maker and the installed builds; the acceleration
# self-test runs the built-in sentence through one build (vulkan if built)
gpu=$(ctl gpu) || fail "nurvoicectl gpu"
echo "  gpu: $gpu"
python3 -c 'import json,sys; g=json.loads(sys.argv[1]); assert g["vendor"] in ("nvidia","amd","intel","other") and isinstance(g["asr_variants"], list), g' "$gpu" \
  || fail "gpu info: $gpu"
AV=cpu; [ -x "$BIN/nurvoice-asr-vulkan" ] && AV=vulkan
[ -x "$BIN/nurvoice-asr-$AV" ] || fail "nurvoice-asr-$AV missing; scripts/build-asr.sh $AV"
QM=$HOME/.local/share/nurvoice/models/ggml-large-v3-turbo-q8_0.bin; [ -f "$QM" ] || QM=""
at=$(ctl accel-test "$AV" "$QM") || fail "accel-test $AV"
python3 -c '
import json,sys
r=json.loads(sys.argv[1])
print("  %s: %d of %d wrong in %d ms: %s" % (sys.argv[2], r["errors"], r["words"], r["elapsed_ms"], r["heard"]))
assert r["passed"] and r["errors"] <= 2, r
' "$at" "$AV" || fail "accel test: $at"
# an ONNX model is tested on cuda only (the card against the processor, tests/e2e-onnx.sh)
ctl accel-test "$AV" parakeet-v3-int8 2>"$WORK/accel-err.log" && fail "accel test ran Parakeet on $AV"
grep -q "an onnx model is tested on cuda" "$WORK/accel-err.log" || fail "accel test with Parakeet: $(cat "$WORK/accel-err.log")"
pass "AccelTest: built-in sentence through nurvoice-asr-$AV recognised, Parakeet on $AV refused"

# 5) model unloads after unload_after_secs
sleep 10
grep -qE "model .* unloaded after" "$WORK/daemon.log" || fail "model not unloaded"
if nvidia-smi --query-compute-apps=pid,process_name --format=csv,noheader | grep -q nurvoiced; then fail "nurvoiced still holds VRAM"; fi
if pgrep -P "$D" >/dev/null; then fail "asr worker still running"; fi
pass "model unloaded, no VRAM held"

# 5a) a schnipsel interrupts a long memo transcription; the memo goes back to the
# queue and is transcribed after the schnipsel. The model is unloaded here: the
# memo job has to start the worker, load the model and transcribe about 20 s,
# while the schnipsel ends after 0.45 s.
kbd down ctrl; kbd down alt; kbd down shift; kbd down space; kbd up space; kbd up shift; kbd up alt; kbd up ctrl
sleep 0.3
for w in s07 s00 s06; do pw-play --target "$SINK" "$ST/wav/$w.wav"; done
sleep 0.3
kbd down ctrl; kbd down alt; kbd down shift; kbd down space; kbd up space; kbd up shift; kbd up alt; kbd up ctrl
sleep 1
MID=$("${BUS[@]}" List u 10 | python3 -c 'import json,sys; r=json.loads(json.load(sys.stdin)["data"][0]); print(([x["id"] for x in r if x["kind"]=="memo" and x["status"]=="queued"] or [""])[0])')
[ -n "$MID" ] || fail "long memo not queued"
if pgrep -P "$D" >/dev/null; then fail "asr worker running before the interrupt"; fi
"${BUS[@]}" TranscribeNow x "$MID" >/dev/null
kbd down ctrl; kbd down alt; kbd down space; kbd up ctrl; kbd up alt
sleep 0.45
kbd up space
for _ in $(seq $((150 * W))); do
  st=$("${BUS[@]}" List u 10 | python3 -c 'import json,sys; r=json.loads(json.load(sys.stdin)["data"][0]); print([x for x in r if x["id"]=='"$MID"'][0]["status"])')
  [ "$st" = done ] && break; sleep 0.2
done
[ "$st" = done ] || fail "interrupted memo not transcribed afterwards (status $st)"
SID2=$("${BUS[@]}" List u 10 | python3 -c 'import json,sys; r=json.loads(json.load(sys.stdin)["data"][0]); print(max(x["id"] for x in r if x["kind"]=="snippet"))')
grep -q "long transcription yields to a dictation" "$WORK/daemon.log" || fail "schnipsel did not abort the memo"
grep -q "transcription $MID aborted, back in the queue" "$WORK/daemon.log" || fail "memo not requeued"
ls_=$(grep -n "transcribed $SID2 " "$WORK/daemon.log" | head -1 | cut -d: -f1)
lm=$(grep -n "transcribed $MID " "$WORK/daemon.log" | head -1 | cut -d: -f1)
[ -n "$ls_" ] && [ -n "$lm" ] && [ "$ls_" -lt "$lm" ] || fail "schnipsel not transcribed before the memo"
n=$("${BUS[@]}" Transcripts x "$MID" | python3 -c 'import json,sys; print(len(json.loads(json.load(sys.stdin)["data"][0])))')
[ "$n" = 1 ] || fail "aborted run left a transcript ($n versions)"
pass "schnipsel interrupts a memo transcription; the memo is requeued and finished afterwards"

# 5b) the settings capture a new chord through the daemon instead of acting on
# it, with the gesture: held, tapped once, tapped twice
capture() {
  "${BUS[@]}" CaptureHotkey u 5 >"$WORK/capture.json" &
  CAP=$!
  sleep 0.5
  eval "$1"
  wait "$CAP" || fail "CaptureHotkey failed"
  python3 -c 'import json,sys; v=json.load(open(sys.argv[1]))["data"][0]; assert v==sys.argv[2], v' "$WORK/capture.json" "$2" \
    || fail "captured: $(cat "$WORK/capture.json"), want $2"
}
capture 'kbd down ctrl; kbd down a; kbd up a; kbd up ctrl' "tap ctrl+a"
capture 'kbd down ctrl; kbd down a; sleep 0.5; kbd up a; kbd up ctrl' "hold ctrl+a"
capture 'kbd down ctrl; kbd down a; kbd up a; sleep 0.1; kbd down a; kbd up a; kbd up ctrl' "double ctrl+a"
pass "hotkey capture returns the pressed chord and its gesture (hold, tap, double tap)"

# 5c) microphone test: 48 kHz capture, noise suppression and +6 dB, nothing archived
before=$("${BUS[@]}" List u 50 | python3 -c 'import json,sys; print(len(json.loads(json.load(sys.stdin)["data"][0])))')
OV=$(wc -l <"$WORK/daemon.log")
"${BUS[@]}" MicTestStart sdb "" 6 true >/dev/null || fail "MicTestStart"
pw-play --target "$SINK" "$ST/wav/s04.wav" &
PLAY=$!
peak=0
for _ in $(seq 20); do
  l=$("${BUS[@]}" MicTestLevel | python3 -c 'import json,sys; print(json.load(sys.stdin)["data"][0])')
  peak=$(python3 -c "print(max($peak, $l))"); sleep 0.1
done
wait "$PLAY"
busctl --user --json=short --timeout=60 call org.nurrobin.NurVoice /org/nurrobin/NurVoice org.nurrobin.NurVoice1 MicTestStop >"$WORK/mictest.json" \
  || fail "MicTestStop"
echo "live peak $peak; $(cat "$WORK/mictest.json")"
python3 -c "assert $peak > 0.01, 'no live level'" || fail "MicTestLevel stayed at zero"
python3 -c '
import json,os,sys
v=json.loads(json.load(open(sys.argv[1]))["data"][0])
assert os.environ["WORD_SHORT"].lower() in v.get("text","").lower(), v
assert -40 < v["speech_db"] < 0 and v["noise_db"] < v["speech_db"] - 10, v
import wave; w=wave.open(v["wav"]); assert w.getframerate()==16000 and w.getnframes() > 16000*2, w.getnframes()
' "$WORK/mictest.json" || fail "mic test result"
after=$("${BUS[@]}" List u 50 | python3 -c 'import json,sys; print(len(json.loads(json.load(sys.stdin)["data"][0])))')
[ "$before" = "$after" ] || fail "mic test was archived"
wait_states "$WORK/daemon.log" "$OV" '^memo hidden$' || fail "pill states of the mic test"
pass "mic test with noise suppression: live level, figures, transcript, not archived, pill shown while it ran"

# 5d) word onset with sounds on: speech that begins with the key press keeps
#     its first word, for every clip of the set. The start sound reaches the
#     microphone as a speaker would put it there: mixed into the played speech
#     45 ms after its start at the loudest step. The transcript must begin with
#     the first word of the clip's sentence, and the archived start must hold
#     the speech, not silence.
[ -n "$ONSET_CLIPS" ] || ONSET_CLIPS=$(cd "$ST/wav" && ls s[0-9]*.wav | sed 's/\.wav$//' | tr '\n' ' ')
ffmpeg -v quiet -i "$ROOT/assets/sounds/snippet_start.wav" -ar 16000 -ac 1 -f s16le "$WORK/start-sound.raw" || fail "start sound at 16 kHz"
python3 -I - "$ST" "$WORK" $ONSET_CLIPS <<'PY' || fail "preparing the onset WAVs"
import json, math, re, struct, sys, wave
st, work, clips = sys.argv[1], sys.argv[2], sys.argv[3:]
refs = json.load(open(f"{st}/sentences.json"))
d = open(f"{work}/start-sound.raw", "rb").read()
sound = struct.unpack("<%dh" % (len(d) // 2), d)
with open(f"{work}/onset-words", "w") as out:
    for n in clips:
        w = wave.open(f"{st}/wav/{n}.wav")
        assert w.getnchannels() == 1 and w.getsampwidth() == 2 and w.getframerate() == 16000, n
        d = w.readframes(w.getnframes())
        a = list(struct.unpack("<%dh" % (len(d) // 2), d))
        win = 160
        on = next(i for i in range(0, len(a) - win, win)
                  if math.sqrt(sum(x * x for x in a[i:i + win]) / win) > 32768 * 10 ** (-40 / 20))
        a = a[max(0, on - win):]   # the first word starts within 10 ms
        for i, x in enumerate(sound):
            j = 45 * 16 + i
            if j < len(a):
                a[j] = max(-32768, min(32767, a[j] + x))
        o = wave.open(f"{work}/onset-{n}.wav", "wb"); o.setnchannels(1); o.setsampwidth(2); o.setframerate(16000)
        o.writeframes(struct.pack("<%dh" % len(a), *a)); o.close()
        first = re.sub(r"\W", "", refs[int(n[1:])].split()[0].lower())
        out.write(f"{n} {first}\n")
PY
onset_lost=()
while read -r n want <&3; do
  echo -n "" | wl-copy
  # the press and the speech start together
  pw-play --target "$SINK" "$WORK/onset-$n.wav" & PLAY=$!
  kbd down ctrl; kbd down alt; kbd down space; kbd up ctrl; kbd up alt
  wait "$PLAY"
  sleep 0.2
  kbd up space
  clip=""
  for _ in $(seq $((100 * W))); do clip=$(wl-paste -n 2>/dev/null || true); [ -n "$clip" ] && break; sleep 0.1; done
  got=$(python3 -I -c 'import re,sys; w=re.sub(r"[^\w ]", " ", sys.argv[1].lower()).split(); print(w[0] if w else "")' "$clip")
  # "OK" and "okay" are the same word
  [ "$got" = ok ] && got=okay; [ "$want" = ok ] && want=okay
  echo "  $n: $clip"
  [ "$got" = "$want" ] || onset_lost+=("$n: '$clip' does not begin with '$want'")
  sid=$("${BUS[@]}" List u 10 | python3 -c 'import json,sys; r=json.loads(json.load(sys.stdin)["data"][0]); print(max(x["id"] for x in r if x["kind"]=="snippet"))')
  audio=$(find "$WORK/data/audio" -name "$(printf '%06d' "$sid")-0.opus")
  # where the speech sits in the capture, and whether its first 100 ms are there
  ffmpeg -nostdin -v quiet -i "$audio" -f s16le -ac 1 -ar 16000 - | python3 -I -c '
import sys, wave
try:
    import numpy as np
except ImportError:
    sys.exit(0)
cap = np.frombuffer(sys.stdin.buffer.read(), "<i2") / 32768
w = wave.open(sys.argv[1]); src = np.frombuffer(w.readframes(w.getnframes()), "<i2") / 32768
seg = cap[:len(src) + 8000]
size = 1 << int(np.ceil(np.log2(len(src) + len(seg))))
c = np.fft.irfft(np.fft.rfft(seg, size) * np.conj(np.fft.rfft(src, size)))
lag = int(np.argmax(c[:len(seg)]))
rms = lambda x: float(np.sqrt(np.mean(x * x))) if len(x) else 0.0
head_src, head_cap = src[160:1760], cap[lag + 160:lag + 1760]
ratio = rms(head_cap) / max(rms(head_src), 1e-9)
print("    speech begins %d ms into the capture; its first 100 ms at %.0f %% of the played level" % (lag // 16, 100 * ratio))
assert ratio > 0.5, "the start of the first word is missing from the archived audio"
' "$WORK/onset-$n.wav" || onset_lost+=("$n: start of the speech missing in the archive")
done 3<"$WORK/onset-words"
[ ${#onset_lost[@]} -eq 0 ] || fail "first word lost at the start of the schnipsel: ${onset_lost[*]}"
pass "word onset: $(wc -l <"$WORK/onset-words") clips with speech from the key press and the start sound in the microphone keep their first word, unmuted"

# 6) kill -9 releases the keyboard at once
kill -9 "$D"; wait "$D" 2>/dev/null || true
kbd "grabbed?"; read -r g <&"${KBD[0]}"; [ "$g" = free ] || fail "keyboard still grabbed after kill -9"
pass "kill -9 released the keyboard"

# 6b) the status tells why the hotkeys do not work: no matching keyboard, and
# no permission for the test keyboard or /dev/uinput (stand-ins without read
# or write access bound over the real device nodes)
kbd_node=""
for n in /sys/class/input/event*; do
  [ "$(cat "$n/device/name" 2>/dev/null)" = "NurVoice selftest kbd $TAG" ] && kbd_node=/dev/input/${n##*/}
done
[ -n "$kbd_node" ] || fail "test keyboard node not found"
: >"$WORK/noinput"; chmod 000 "$WORK/noinput"
: >"$WORK/nouinput"; chmod 000 "$WORK/nouinput"
for case in "nomatch|keyboards 0|fr|0 true" "noinput|no_access /dev/input|auto|0 true" "nouinput|no_access /dev/uinput|auto|0 false"; do
  IFS='|' read -r name want lang wantdesk <<<"$case"
  wrap=(); filter="NurVoice selftest kbd $TAG"; envlang=(LANG=fr_FR.UTF-8)
  case $name in
    nomatch) filter="NurVoice no such keyboard" ;;
    noinput) wrap=(bwrap --dev-bind / / --bind "$WORK/noinput" "$kbd_node" --die-with-parent --); envlang=(LANG=C) ;;
    nouinput) wrap=(bwrap --dev-bind / / --bind "$WORK/nouinput" /dev/uinput --die-with-parent --); envlang=(LANG=C) ;;
  esac
  env "${envlang[@]}" NURVOICE_DATA_DIR="$WORK/data-$name" NURVOICE_CONFIG="$WORK/config-std.toml" NURVOICE_DEVICE_FILTER="$filter" \
    NURVOICE_PASTE_NAME="NurVoice selftest paste $TAG" NURVOICE_AI_STUB_LOG="$WORK/ai-$name.log" \
    "${wrap[@]}" "$BIN/nurvoiced" >"$WORK/daemon-$name.log" 2>&1 &
  P=$!
  for _ in $(seq 50); do grep -q "nurvoiced ready" "$WORK/daemon-$name.log" && break; sleep 0.1; done
  grep -q "nurvoiced ready" "$WORK/daemon-$name.log" || { cat "$WORK/daemon-$name.log"; fail "$name: daemon did not start"; }
  got=""
  for _ in $(seq 20); do got=$(hotkeys); [ "$got" = "$want" ] && break; sleep 0.1; done
  [ "$got" = "$want" ] || { cat "$WORK/daemon-$name.log"; fail "$name: status hotkeys '$got', want '$want'"; }
  grep -q "language $lang," "$WORK/daemon-$name.log" || { cat "$WORK/daemon-$name.log"; fail "$name: language not $lang"; }
  # nurvoicectl status: no keyboard taken, /dev/uinput as the stand-in leaves it
  got=$(desk "$WORK/data-$name")
  [ "${got% *}" = "$wantdesk" ] || fail "$name: nurvoicectl status '$got', want '$wantdesk …'"
  if [ "$name" != nomatch ]; then grep -q "no permission for ${want#no_access }" "$WORK/daemon-$name.log" || fail "$name: no error in the log"; fi
  kill "$P"; wait "$P" 2>/dev/null || true
  sleep 0.3
  kbd "grabbed?"; read -r g <&"${KBD[0]}"; [ "$g" = free ] || fail "$name: keyboard still grabbed"
done
pass "status without a matching keyboard (keyboards 0) and without permission for /dev/input and /dev/uinput (no_access, 0 keyboards; the test keyboard unreadable; uinput false); LANG=fr gives fr, LANG=C auto"

# 7) standard family (config without hotkey lines): a new daemon on its own archive;
# a crash report from before its start must show up in its status (7e)
mkdir -p "$WORK/data2/crashes"
printf 'NurVoice crash report\nprogram: nurvoice-asr\nversion: 0.0.1\ntime: %s\nmessage: test crash\n\nbacktrace:\n' \
  "$(date -u +%FT%TZ)" >"$WORK/data2/crashes/nurvoice-asr-test-1.txt"
NURVOICE_DATA_DIR="$WORK/data2" NURVOICE_CONFIG="$WORK/config-std.toml" NURVOICE_DEVICE_FILTER="NurVoice selftest kbd $TAG" \
  NURVOICE_PASTE_NAME="NurVoice selftest paste $TAG" NURVOICE_SOUND_SINK="$DESK" NURVOICE_AI_STUB_LOG="$WORK/ai.log" \
  "$BIN/nurvoiced" >"$WORK/daemon2.log" 2>&1 &
D=$!
PIDS+=("$D")
for _ in $(seq 300); do grep -q "nurvoiced ready" "$WORK/daemon2.log" && break; sleep 0.1; done
grep -q "nurvoiced ready" "$WORK/daemon2.log" || { cat "$WORK/daemon2.log"; fail "standard daemon did not start"; }
sleep 0.3
kbd "grabbed?"; read -r g <&"${KBD[0]}"; [ "$g" = grabbed ] || fail "test keyboard not grabbed by the standard daemon"
rows() { "${BUS[@]}" List u 20 | python3 -c 'import json,sys; print(json.dumps(json.loads(json.load(sys.stdin)["data"][0])))'; }
status() { "${BUS[@]}" Status | python3 -c 'import json,sys; print(str(json.loads(json.load(sys.stdin)["data"][0])[sys.argv[1]]).lower())' "$1"; }
# newest id of this kind, 0 if none
max_id() { rows | python3 -c 'import json,sys; print(max([x["id"] for x in json.load(sys.stdin) if x["kind"]==sys.argv[1]] or [0]))' "$1"; }
# waits until a row of this kind newer than id $2 exists and is done; prints its id and text
wait_done() {
  for _ in $(seq $((150 * W))); do
    r=$(rows | python3 -c '
import json,sys
r=[x for x in json.load(sys.stdin) if x["kind"]==sys.argv[1] and x["id"]>int(sys.argv[2])]
r=max(r, key=lambda x: x["id"]) if r else None
print(r["status"] if r else "none", r["id"] if r else 0, (r["text"] or "") if r else "")' "$1" "$2")
    [ "${r%% *}" = done ] && { echo "${r#* }"; return 0; }
    sleep 0.2
  done
  echo "$r"; return 1
}
# ctrl+meta held around the standard chords; the fake keyboard types faster than a tap
std_down() { kbd down ctrl; kbd down meta; }
std_up() { kbd up meta; kbd up ctrl; }

# 7a) schnipsel: hold ctrl+meta+space
echo -n "" | wl-copy
std_down; kbd down space
sleep 0.3
pw-play --target "$SINK" "$ST/wav/s03.wav"
sleep 0.3
kbd up space; std_up
for _ in $(seq $((100 * W))); do clip=$(wl-paste -n 2>/dev/null || true); [ -n "$clip" ] && break; sleep 0.1; done
echo "clipboard: $clip"
[[ "${clip,,}" == *"${WORD_SNIPPET,,}"* ]] || fail "standard schnipsel not in clipboard"
pass "standard: holding ctrl+meta+space dictates a schnipsel"

# 7a2) one tap and no second press: its recording ends with the double-tap window, nothing saved
std_down; kbd down space; kbd up space; std_up
for _ in $(seq 20); do grep -q "tap: dictation of [0-9]* ms discarded" "$WORK/daemon2.log" && break; sleep 0.1; done
grep -q "tap: dictation of [0-9]* ms discarded" "$WORK/daemon2.log" || fail "a single tap was not discarded"
[ "$(status long_recording)" = false ] && [ "$(status short_recording)" = false ] || fail "a single tap left a recording running"
pass "standard: a single tap records until its window ends, then is discarded"

# 7b) memo: ctrl+meta+space tapped twice starts it, one tap stops it; the memo
#     is the recording the first press started
prev=$(max_id memo)
OV=$(wc -l <"$WORK/daemon2.log")
# a third press 80 ms after the double tap (a triple tap, a bouncing key) must not stop it
std_down; kbd down space; kbd up space; kbd down space; kbd up space; kbd sleep 80; kbd down space; kbd up space; std_up
sleep 0.6
[ "$(status long_recording)" = true ] || fail "double tap did not start a memo, or a third press ended it"
pw-play --target "$SINK" "$ST/wav/s02.wav"
std_down; kbd down space; kbd up space; std_up
sleep 0.5
[ "$(status long_recording)" = false ] || fail "tap did not stop the memo"
# the pill of the tap became the memo's and goes with the memo's end
wait_states "$WORK/daemon2.log" "$OV" "memo hidden$" || fail "the pill stayed after the memo ended"
for _ in $(seq 300); do [ "$(max_id memo)" -gt "$prev" ] && break; sleep 0.1; done
# s02 is longer than memo_now_max_secs, so the memo waits for the GPU like any long one
"${BUS[@]}" TranscribeNow x 0 >/dev/null
grep -q "tap: the capture of Snippet goes on as Memo" "$WORK/daemon2.log" || fail "the memo did not continue the first tap's recording"
grep -q "hotkey Ignored: Nothing" "$WORK/daemon2.log" || fail "the third press was not swallowed"
r=$(wait_done memo "$prev") || fail "double-tap memo not transcribed: $r"
text=${r#* }
echo "memo: $text"
[[ "${text,,}" == *"${WORD_MEMO,,}"* ]] || fail "memo text: $text"
# asked for (TranscribeNow), so its text is in the clipboard too, unpasted
for _ in $(seq 30); do clip=$(wl-paste -n 2>/dev/null || true); [[ "${clip,,}" == *"${WORD_MEMO,,}"* ]] && break; sleep 0.1; done
[[ "${clip,,}" == *"${WORD_MEMO,,}"* ]] || fail "memo not in the clipboard: $clip"
pass "the memo someone waited for is in the clipboard"
n=$(rows | python3 -c 'import json,sys; print(len(json.load(sys.stdin)))')
[ "$n" = 2 ] || fail "expected one schnipsel and one memo, got: $(rows)"
pass "standard: double tap of ctrl+meta+space starts a memo that a third quick press leaves running, one tap stops it"

# 7b2) AI notes on: the memo gets title and summary from the stub program,
#      through the GPU queue (Whisper is unloaded first)
MEMO=$(max_id memo)
ai_row() { rows | python3 -c 'import json,sys; print(json.dumps([x for x in json.load(sys.stdin) if x["id"]==int(sys.argv[1])][0]))' "$1"; }
ai_status() { ai_row "$1" | python3 -c 'import json,sys; print(json.load(sys.stdin)["ai_status"])'; }
for _ in $(seq $((100 * W))); do
  st=$(ai_status "$MEMO")
  [ "$st" = done ] || [ "$st" = failed ] && break; sleep 0.2
done
echo "memo with AI notes: $(ai_row "$MEMO")"
ai_row "$MEMO" | python3 -c '
import json,os,sys
r=json.load(sys.stdin)
assert r["ai_status"]=="done", r
assert r["title"].startswith("Stub: "), r["title"]
s=r["summary"]
assert s["overview"].startswith("Stub-Überblick über") and s["action_items"] and s["open_questions"]==["Stimmt das?"], s
assert os.environ["WORD_MEMO"].lower() in r["text"].lower(), "transcript untouched"
' || fail "memo AI notes"
[ "$(cat "$WORK/ai.log")" = "$(printf 'haiku title\nsonnet summary')" ] || fail "AI program runs: $(cat "$WORK/ai.log")"
grep -q "AI notes on: Program .*ai-stub (through the GPU queue)" "$WORK/daemon2.log" || fail "AI worker not on the GPU queue"
grep -q "GPU free for a local AI model: speech model" "$WORK/daemon2.log" || fail "Whisper not unloaded before the queued AI job"
"${BUS[@]}" Transcripts x "$MEMO" | python3 -c '
import json,sys
t=json.loads(json.load(sys.stdin)["data"][0])
assert t[-1]["ai_status"]=="done" and t[-1]["title"].startswith("Stub: ") and t[-1]["summary"], t[-1]
' || fail "Transcripts without the notes"
pass "AI on: memo -> title and summary (overview, action items, questions) through the GPU queue"

# 7b3) Resummarize runs the stub again; the connection test uses a config without saving it
"${BUS[@]}" Resummarize x "$MEMO" >/dev/null || fail "Resummarize"
for _ in $(seq 100); do [ "$(wc -l <"$WORK/ai.log")" -ge 4 ] && break; sleep 0.1; done
[ "$(wc -l <"$WORK/ai.log")" -ge 4 ] || fail "Resummarize did not run the AI program"
cfg_json=$(python3 -c 'import json,sys; print(json.dumps({"provider":"program","command":sys.argv[1],"args":["--model","{model}"],"title_model":"test-model"}))' "$BIN/ai-stub")
busctl --user --json=short --timeout=60 call org.nurrobin.NurVoice /org/nurrobin/NurVoice org.nurrobin.NurVoice1 AiTest ss "$cfg_json" "" >"$WORK/aitest.json" \
  || fail "AiTest"
python3 -c 'import json,sys; v=json.loads(json.load(open(sys.argv[1]))["data"][0]); assert v["title"].startswith("Stub: A short test"), v' "$WORK/aitest.json" \
  || fail "AiTest: $(cat "$WORK/aitest.json")"
grep -q "^test-model title$" "$WORK/ai.log" || fail "AiTest did not use the given config"
if grep -q "test-model" "$WORK/config-std.toml"; then fail "AiTest saved the config"; fi
pass "Resummarize and AiTest (unsaved config) over D-Bus"

# 7c) gespräch: ctrl+meta+alt+space tapped starts it, again stops it;
#     microphone and desktop become two tracks
prev=$(max_id meeting)
OV=$(wc -l <"$WORK/daemon2.log")
gespraech() { std_down; kbd down alt; kbd down space; kbd up space; kbd up alt; std_up; }
listen_desk "$WORK/sounds-meeting.wav"
gespraech
sleep 0.3
[ "$(status meeting_recording)" = true ] || fail "ctrl+meta+alt+space did not start a gespräch"
pw-play --target "$DESK" "$ST/wav/s04.wav"
gespraech
sleep 0.5
[ "$(status meeting_recording)" = false ] || fail "gespräch did not stop"
stop_listen
wait_states "$WORK/daemon2.log" "$OV" '^memo hidden$' || fail "pill states of the gespräch"
for _ in $(seq 300); do [ "$(max_id meeting)" -gt "$prev" ] && break; sleep 0.1; done
MID=$(rows | python3 -c '
import json,sys
r=[x for x in json.load(sys.stdin) if x["kind"]=="meeting" and x["id"]>int(sys.argv[1])]
assert len(r)==1, r; assert r[0]["status"]=="queued", r[0]; print(r[0]["id"])' "$prev") \
  || fail "gespräch not archived as a queued meeting: $(rows)"
python3 -I - "$WORK/data2/nurvoice.db" "$MID" "$DESK" <<'PY' || fail "gespräch tracks"
import json, sqlite3, sys
db = sqlite3.connect(f"file:{sys.argv[1]}?mode=ro", uri=True)
src = [json.loads(s) for (s,) in db.execute("SELECT source FROM tracks WHERE recording_id=? ORDER BY id", (int(sys.argv[2]),))]
print("tracks:", src)
assert len(src) == 2, src
assert "Mic" in src[0] and src[1] == {"Desktop": {"sink": sys.argv[3]}}, src
PY
"${BUS[@]}" TranscribeNow x "$MID" >/dev/null
r=$(wait_done meeting "$prev") || fail "gespräch not transcribed: $r"
text=${r#* }
echo "gespräch: $text"
# Whisper spells the German "reconnectet" of s04 also as "reconnected";
# either counts
WORD_SHORT_ALT=${WORD_SHORT/reconnectet/reconnected}
[[ "${text,,}" == *"${WORD_SHORT,,}"* || "${text,,}" == *"${WORD_SHORT_ALT,,}"* ]] || fail "gespräch text: $text"
# speaker lines: "[00:01] <other side>: ...", the desktop sentence on the other side's track
python3 -I -c '
import re, sys
turns = re.findall(r"^\[\d\d:\d\d\] ([^:]+): (.*)$", sys.argv[1], re.M)
assert turns and any(w.lower() in t.lower() for _, t in turns for w in sys.argv[2:]), turns
' "$text" "$WORD_SHORT" "$WORD_SHORT_ALT" || fail "gespräch without speaker lines: $text"
pass "standard: ctrl+meta+alt+space records a gespräch (mic + desktop, pill shown throughout), TranscribeNow transcribes it with speaker lines"
# its start sound played into the very sink the desktop track records, as the
# capture opened; the desktop track leaves NurVoice's own sound out, so it
# begins with the speech; the stop sound came after the capture ended
heard=$(bursts "$WORK/sounds-meeting.wav")
track=$(find "$WORK/data2/audio" -name "$(printf '%06d' "$MID")-1.opus")
kept=$(bursts "$track")
echo "desk sink (start ms, length ms):" $heard " / desktop track:" $kept
python3 -I -c '
import sys
heard = [tuple(map(int, l.split())) for l in sys.argv[1].splitlines()]
kept = [tuple(map(int, l.split())) for l in sys.argv[2].splitlines()]
assert len(heard) >= 2 and heard[0][1] <= 200, heard    # start sound, then speech (and the stop sound)
assert heard[1][0] - heard[0][0] >= 300, heard           # the speech came well after the start sound
first = next(i for i, (t, n) in enumerate(kept) if t >= 300)   # the speech, in bursts split by its pauses
before, speech = kept[:first], kept[first:]
assert not before, kept                                  # no start sound
assert sum(n for _, n in speech) > 1000 and speech[-1][1] > 300, kept   # ends with speech: no stop sound
' "$heard" "$kept" || fail "gespräch sounds: sink $heard, track $kept"
pass "gespräch: start and stop sound played into the recorded desktop sink; the desktop track holds the speech and neither sound"
for _ in $(seq $((100 * W))); do st=$(ai_status "$MID"); [ "$st" = done ] && break; sleep 0.2; done
[ "$st" = done ] || fail "gespräch AI notes: $(ai_row "$MID")"
pass "AI on: the gespräch gets title and summary too"
NOTE=$(check_note "$WORK/vault2" "$MID" meeting) || fail "gespräch note: $NOTE"
STEM=$(basename "$NOTE" .md)
grep -qx "!\[\[$STEM\.ogg\]\]" "$NOTE" && ! grep -q ' meeting mic\.ogg\]\]$' "$NOTE" || fail "gespräch mix not embedded: $(cat "$NOTE")"
MIX=$(find "$WORK/vault2/audio" -name "$STEM.ogg"); TMIC=$(find "$WORK/vault2/audio" -name "$STEM mic.ogg"); TDESK=$(find "$WORK/vault2/audio" -name "$STEM desktop.ogg")
[ -n "$MIX" ] && [ -n "$TMIC" ] && [ -n "$TDESK" ] || fail "gespräch audio in the note folder: $(ls "$(dirname "$MIX$TMIC")")"
# both parts are in the mix: where a track is loud, the mix is about as loud (or louder, both at once)
python3 -I -c '
import math, struct, subprocess, sys
def pcm(p):
    b = subprocess.run(["ffmpeg", "-v", "quiet", "-i", p, "-f", "s16le", "-ac", "1", "-ar", "16000", "-"], capture_output=True, check=True).stdout
    return struct.unpack("<%dh" % (len(b) // 2), b)
mix, mic, desk = (pcm(p) for p in sys.argv[1:4])
win = 1600
def db(s, i): w = s[i:i + win]; return 20 * math.log10(max(1e-9, math.sqrt(sum(x * x for x in w) / max(1, len(w))) / 32768))
n = min(len(mix), len(mic), len(desk))
checked = 0
# this gespräch speaks on the desktop only; the unit test checks a mix with both speaking
for name, t in (("microphone", mic), ("other side", desk)):
    loud = [i for i in range(0, n - win, win) if db(t, i) > -45]
    if not loud:
        print(f"{name}: silent, nothing to find in the mix")
        continue
    checked += 1
    gap = sum(db(mix, i) - db(t, i) for i in loud) / len(loud)
    print(f"{name}: {len(loud)} loud windows, mix minus track {gap:+.1f} dB")
    assert gap > -3, f"{name} is missing in the mix ({gap:.1f} dB)"
assert checked, "both tracks silent"
' "$MIX" "$TMIC" "$TDESK" || fail "level check of the mixed gespräch"
for _ in $(seq 50); do grep -qx "## Summary" "$NOTE" && break; sleep 0.1; done
grep -qx "## Summary" "$NOTE" && grep -qx "### Action items" "$NOTE" && grep -q '^title: "\?Stub: ' "$NOTE" \
  || fail "gespräch note without AI notes: $(cat "$NOTE")"
pass "note folder: gespräch -> one mixed file embedded (both tracks in it by level), the tracks next to it; AI title and summary in the note"

# 7d) capslock alone, with ctrl and with shift reaches the system unchanged
MIRROR_DEV=$(command grep -lx "NurVoice mirror (NurVoice selftest kbd $TAG)" /sys/class/input/event*/device/name | head -1 | cut -d/ -f5 || true)
[ -n "$MIRROR_DEV" ] || fail "mirror keyboard missing"
python3 -I -c '
import struct, sys, select
f = open(sys.argv[1], "rb", buffering=0)
out = []
while select.select([f], [], [], 10)[0]:
    sec, usec, t, c, v = struct.unpack("llHHi", f.read(24))
    if t == 1 and c == 58 and v != 2:
        out.append(f"{c}:{v}")
        if len(out) == 6: break
print(" ".join(out))
' "/dev/input/$MIRROR_DEV" >"$WORK/caps.log" 2>&1 &
CAPS_READER=$!
sleep 0.3
before=$(rows | python3 -c 'import json,sys; print(len(json.load(sys.stdin)))')
kbd down capslock; kbd up capslock
kbd down ctrl; kbd down capslock; kbd up capslock; kbd up ctrl
kbd down shift; kbd down capslock; kbd up capslock; kbd up shift
wait "$CAPS_READER" || true
# KEY_CAPSLOCK 58: three presses and releases passed on
[ "$(cat "$WORK/caps.log")" = "58:1 58:0 58:1 58:0 58:1 58:0" ] || fail "capslock events: $(cat "$WORK/caps.log")"
sleep 0.5
[ "$(status short_recording)$(status long_recording)$(status meeting_recording)" = falsefalsefalse ] || fail "capslock started a recording"
after=$(rows | python3 -c 'import json,sys; print(len(json.load(sys.stdin)))')
[ "$before" = "$after" ] || fail "capslock created a recording"
pass "capslock, ctrl+capslock and shift+capslock reach the system unchanged"

# 7e) the status names the crash report found at start; the diagnostics bundle
# holds what helps but no audio and no transcript
ctl2() { NURVOICE_DATA_DIR="$WORK/data2" "$BIN/nurvoicectl" "$@"; }
ctl2 status | python3 -c 'import json,sys; c=json.load(sys.stdin)["last_crash"]; assert c and c["message"]=="test crash", c' \
  || fail "last crash not in the status"
ctl2 diagnose 200 >"$WORK/diag.json" || fail "nurvoicectl diagnose"
rows >"$WORK/rows.json"
python3 -I - "$WORK/diag.json" "$WORK/rows.json" "$WORK/data2" <<'PY' || fail "diagnostics bundle"
import json, sys, zipfile
d, rows = json.load(open(sys.argv[1])), json.load(open(sys.argv[2]))
assert d["path"].startswith(sys.argv[3] + "/diagnose/"), d
z = zipfile.ZipFile(d["path"])
names = z.namelist()
assert z.testzip() is None and names == d["files"], names
for want in ["info.txt", "status.json", "config.toml", "gpu.json", "microphones.json", "models.json", "crashes/nurvoice-asr-test-1.txt"]:
    assert want in names, (want, names)
assert not [n for n in names if n.rsplit(".", 1)[-1] in ("wav", "opus", "ogg", "db")], names
blob = "".join(z.read(n).decode() for n in names)
said = [r["text"] for r in rows if r.get("text")] + [r["title"] for r in rows if r.get("title")]
assert said, rows
for t in said:
    assert t[:25] not in blob, t
print("bundle:", ", ".join(names))
PY
pass "status names the last crash; the diagnostics bundle has no audio and no transcript"

# 7f) my data: a new archive keeps schnipsel audio 30 days; export as notes
#     with audio; the retention rule takes only old schnipsel audio; DeleteAudio
#     keeps the text; Delete takes rows, audio and the own note files and tells
#     subscribers; DeleteAll leaves nothing
[ "$(ctl2 status | python3 -c 'import json,sys; print(json.load(sys.stdin).get("snippet_audio_days"))')" = 30 ] \
  || fail "a new archive does not keep schnipsel audio 30 days: $(ctl2 status)"
opus_of() { find "$WORK/data2/audio" -name "$(printf %06d "$1")-*.opus" 2>/dev/null | sort; }
SNIP2=$(max_id snippet); MEMO2=$(max_id memo); GESP=$MID
[ "$SNIP2" -gt 0 ] && [ "$MEMO2" -gt 0 ] && [ -n "$(opus_of "$SNIP2")" ] && [ -n "$(opus_of "$MEMO2")" ] \
  || fail "recordings for the data steps: $SNIP2 $MEMO2"
mkdir -p "$WORK/export"
ctl2 export "$WORK/export" >"$WORK/export-all.json" || fail "export all"
ctl2 export "$WORK/export" "$MEMO2" >"$WORK/export-one.json" || fail "export one"
rows >"$WORK/rows.json"
python3 -I - "$WORK/export-all.json" "$WORK/export-one.json" "$WORK/rows.json" "$WORK/export" "$MEMO2" <<'PY' || fail "export"
import json, os, sys
alle, eins, rows = (json.load(open(a)) for a in sys.argv[1:4])
assert alle["path"].startswith(sys.argv[4] + "/NurVoice export ") and alle["path"] != eins["path"], (alle, eins)
def notes(folder):
    out = {}
    for d, _, files in os.walk(folder):
        for f in files:
            if f.endswith(".md"):
                text = open(os.path.join(d, f)).read()
                ids = [l[4:] for l in text.splitlines() if l.startswith("id: ")]
                out[int(ids[0])] = text
    return out
def oggs(folder):
    return [f for _, _, fs in os.walk(folder) for f in fs if f.endswith(".ogg")]
n = notes(alle["path"])
assert sorted(n) == sorted(r["id"] for r in rows), (sorted(n), [r["id"] for r in rows])
assert alle["notes"] == len(rows) and alle["audio"] == len(oggs(alle["path"])) >= len(rows), alle
for r in rows:
    if r.get("text"):
        assert "\n## Transcript\n\n" + r["text"].strip() + "\n" in n[r["id"]], (r["id"], n[r["id"]])
    for line in n[r["id"]].splitlines():
        if line.startswith("![["):
            assert line[3:-2] in oggs(alle["path"]), line
one = notes(eins["path"])
assert list(one) == [int(sys.argv[5])] and eins["notes"] == 1 and eins["audio"] == 1, (list(one), eins)
print("export:", alle["notes"], "notes,", alle["audio"], "audio files")
PY
pass "export: every recording as a note with its audio in a new folder, one recording into a second"

# the retention rule runs at start: schnipsel and memo 40 days old, the daemon restarted
kill "$D"; wait "$D" 2>/dev/null || true
# the times move back afterwards: the note folder finds a note's audio by the recording's month
CREATED=$(python3 -I - "$WORK/data2/nurvoice.db" "$SNIP2" "$MEMO2" <<'PY'
import json, sqlite3, sys, time
db = sqlite3.connect(sys.argv[1])
ids = [int(sys.argv[2]), int(sys.argv[3])]
print(json.dumps({i: db.execute("SELECT created_at FROM recordings WHERE id = ?", (i,)).fetchone()[0] for i in ids}))
db.executemany("UPDATE recordings SET created_at = ? WHERE id = ?", [(int(time.time()) - 40 * 86400, i) for i in ids])
db.commit()
PY
)
NURVOICE_DATA_DIR="$WORK/data2" NURVOICE_CONFIG="$WORK/config-std.toml" NURVOICE_DEVICE_FILTER="NurVoice selftest kbd $TAG" \
  NURVOICE_PASTE_NAME="NurVoice selftest paste $TAG" NURVOICE_SOUND_SINK="$DESK" NURVOICE_AI_STUB_LOG="$WORK/ai.log" \
  "$BIN/nurvoiced" >"$WORK/daemon2b.log" 2>&1 &
D=$!
PIDS+=("$D")
for _ in $(seq 300); do grep -q "nurvoiced ready" "$WORK/daemon2b.log" && break; sleep 0.1; done
grep -q "nurvoiced ready" "$WORK/daemon2b.log" || { cat "$WORK/daemon2b.log"; fail "standard daemon did not start again"; }
for _ in $(seq 100); do grep -q "retention: audio of 1 schnipsel older than 30 days deleted" "$WORK/daemon2b.log" && break; sleep 0.1; done
grep -q "retention: audio of 1 schnipsel older than 30 days deleted" "$WORK/daemon2b.log" || fail "retention did not run: $(grep retention "$WORK/daemon2b.log")"
[ -z "$(opus_of "$SNIP2")" ] || fail "the old schnipsel kept its audio"
[ -n "$(opus_of "$MEMO2")" ] || fail "the retention rule took a memo's audio"
rows | python3 -c 'import json,sys; r=[x for x in json.load(sys.stdin) if x["id"]==int(sys.argv[1])][0]; assert r["text"], r' "$SNIP2" \
  || fail "the schnipsel lost its text"
python3 -I - "$WORK/data2/nurvoice.db" "$CREATED" <<'PY'
import json, sqlite3, sys
db = sqlite3.connect(sys.argv[1], timeout=10)
db.executemany("UPDATE recordings SET created_at = ? WHERE id = ?", [(t, int(i)) for i, t in json.loads(sys.argv[2]).items()])
db.commit()
PY
pass "retention: the 40-day-old schnipsel lost its audio at start, its text stays; the memo of the same age keeps its audio"

ctl2 events >"$WORK/events.log" 2>&1 &
EV=$!
PIDS+=("$EV")
sleep 0.3
# DeleteAudio: the memo's audio goes in the archive and the note folder, its note and text stay
MNOTE=$(note_for "$WORK/vault2" "$MEMO2")
[ -n "$MNOTE" ] && grep -q '\.ogg\]\]' "$MNOTE" || fail "memo note before DeleteAudio: $MNOTE"
ctl2 delete-audio "$MEMO2" >/dev/null || fail "DeleteAudio"
[ -z "$(opus_of "$MEMO2")" ] || fail "DeleteAudio left the archive's audio"
for _ in $(seq 50); do grep -q '\.ogg\]\]' "$MNOTE" || break; sleep 0.1; done
! grep -q '\.ogg\]\]' "$MNOTE" && grep -qx "## Transcript" "$MNOTE" || fail "memo note after DeleteAudio: $(cat "$MNOTE")"
[ -z "$(find "$WORK/vault2/audio" -name "$(basename "$MNOTE" .md).ogg")" ] || fail "the memo's audio stayed in the note folder"
rows | python3 -c 'import json,sys; r=[x for x in json.load(sys.stdin) if x["id"]==int(sys.argv[1])][0]; assert r["text"], r' "$MEMO2" \
  || fail "the memo lost its text"
ctl2 delete-audio "$MEMO2" >/dev/null || fail "DeleteAudio a second time"
pass "DeleteAudio: the memo's audio is gone in archive and note folder; note, transcript and row stay"

# Delete: the gespräch's rows, both tracks, its note and its audio in the note folder
GNOTE=$(note_for "$WORK/vault2" "$GESP")
GTRACKS=$(opus_of "$GESP" | wc -l)
GOGG=$(find "$WORK/vault2/audio" -name "$(basename "$GNOTE" .md) *.ogg" | wc -l)
[ "$GTRACKS" = 2 ] && [ "$GOGG" = 2 ] || fail "gespräch before Delete: $GTRACKS tracks, $GOGG audio files in the note folder"
[ -n "$(find "$WORK/vault2/audio" -name "$(basename "$GNOTE" .md).ogg")" ] || fail "gespräch mix missing before Delete"
ctl2 delete "$GESP" >/dev/null || fail "Delete"
[ -z "$(opus_of "$GESP")" ] && [ ! -e "$GNOTE" ] && [ -z "$(find "$WORK/vault2/audio" -name "$(basename "$GNOTE" .md)*.ogg")" ] \
  || fail "Delete left files: $(opus_of "$GESP") $GNOTE"
rows | python3 -c 'import json,sys; assert all(x["id"]!=int(sys.argv[1]) for x in json.load(sys.stdin))' "$GESP" || fail "the gespräch is still listed"
ctl2 transcripts "$GESP" | python3 -c 'import json,sys; assert json.load(sys.stdin)==[]' || fail "transcript versions of the deleted gespräch"
for _ in $(seq 30); do grep -q "\"Removed\",\"data\":{\"id\":$GESP}" "$WORK/events.log" && break; sleep 0.1; done
grep -q "\"Removed\",\"data\":{\"id\":$GESP}" "$WORK/events.log" || fail "no Removed event: $(cat "$WORK/events.log")"
ctl2 delete "$GESP" 2>/dev/null && fail "a second Delete of the same recording worked"
pass "Delete: rows, versions, both tracks, the note and its audio gone; subscribers got Removed"

# DeleteAll
n=$(rows | python3 -c 'import json,sys; print(len(json.load(sys.stdin)))')
[ "$(ctl2 delete-all)" = "$n" ] || fail "DeleteAll did not delete all $n"
[ "$(rows)" = "[]" ] || fail "rows after DeleteAll: $(rows)"
[ -z "$(find "$WORK/data2/audio" -name '*.opus')" ] || fail "audio after DeleteAll"
[ -z "$(grep -rlx --include='*.md' 'id: [0-9]*' "$WORK/vault2" 2>/dev/null)" ] || fail "notes after DeleteAll"
[ -d "$WORK/export" ] && [ -n "$(find "$WORK/export" -name '*.md')" ] || fail "DeleteAll touched the export"
kill "$EV" 2>/dev/null || true
pass "DeleteAll: no row, no audio, no note of NurVoice left; the export stays"

# 8) sounds = false: a third daemon on its own archive plays nothing
kill "$D"; wait "$D" 2>/dev/null || true
{ grep -v '^min_snippet_ms' "$WORK/config-std.toml" | sed '/^\[ai\]/,$d'; printf 'sounds = false\nmin_snippet_ms = 2000\n'; } >"$WORK/config-off.toml"
NURVOICE_DATA_DIR="$WORK/data3" NURVOICE_CONFIG="$WORK/config-off.toml" NURVOICE_DEVICE_FILTER="NurVoice selftest kbd $TAG" \
  NURVOICE_PASTE_NAME="NurVoice selftest paste $TAG" NURVOICE_SOUND_SINK="$DESK" \
  "$BIN/nurvoiced" >"$WORK/daemon3.log" 2>&1 &
D=$!
PIDS+=("$D")
for _ in $(seq 50); do grep -q "nurvoiced ready" "$WORK/daemon3.log" && break; sleep 0.1; done
grep -q "nurvoiced ready" "$WORK/daemon3.log" || fail "daemon with sounds off did not start"
sleep 0.3
kbd "grabbed?"; read -r g <&"${KBD[0]}"; [ "$g" = grabbed ] || fail "test keyboard not grabbed by the daemon with sounds off"
listen_desk "$WORK/sounds-off.wav"
# a schnipsel shorter than min_snippet_ms: start and "too short" would sound
std_down; kbd down space; sleep 0.6; kbd up space; std_up
sleep 0.5
stop_listen
grep -q "dictation of .* ms dropped" "$WORK/daemon3.log" || fail "the short schnipsel did not reach the daemon"
b=$(bursts "$WORK/sounds-off.wav")
[ -z "$b" ] || fail "sounds = false, yet the sink heard: $b"
pass "sounds = false: a schnipsel plays nothing"

echo "--- daemon log ---"; cat "$WORK/daemon.log"
echo "--- standard daemon log ---"; cat "$WORK/daemon2.log"
INNER
