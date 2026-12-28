#!/usr/bin/env bash
# End-to-end test of a gespräch with speakers, leaving the real
# desktop alone:
#  - two test apps are pw-play streams with their own application.name,
#    playing into a null sink that stands in for the loudspeakers
#  - the microphone is a remap source fed from another null sink
#  - private D-Bus session, own IPC socket, throwaway archive, no keyboard
#    (the device filter matches nothing), no overlay; the daemon's sounds
#    play into the loudspeaker sink, as on a real desktop
# Checks: the app list; a gespräch that records only one app, with the
# transcript labelled by speaker; the app ending mid-gespräch and coming
# back; echo of the loudspeaker in the microphone; the whole desktop without
# NurVoice's own sound; remembered names; that nothing of the gespräch is
# left in PipeWire afterwards. Without the speaker model the other side keeps
# one label. Then a second daemon with the speaker model: three
# voices on the other side told apart and scored against the reference, a
# schnipsel that interrupts the speaker separation, names given afterwards
# (also to a gespräch of two tracks), the separation's process gone, idle.
# Usage: flock /tmp/ml-heavy.lock tests/e2e-meeting.sh   (needs target/release
# with nurvoiced, nurvoicectl, fake-kbd, diar-score, nurvoice-asr-cpu and a
# transcription child, see e2e-daemon.sh; the speaker step needs the
# conversation set and the speaker model, see tests/voice/SOURCE.txt:
#   DIAR_SET (default ~/.cache/nurvoice-diar/set) and SPEAKER_MODEL (default
#   ~/.cache/nurvoice-diar/models/sortformer, a folder with the ONNX file);
#   without them that step is skipped)
# NV_KEEP_ARCHIVE=DIR copies archive and note folder there at the end (for
# screenshots of the detail).
set -euo pipefail
cd "$(dirname "$0")/.."
source tests/guard.sh
drop_gpu_lock
trap_signals
export GUARD=$PWD/tests/guard.sh
ROOT=$PWD
ST=$ROOT/tests/voice
. "$ST/e2e.env"
BIN=$ROOT/target/release
WORK=$(mktemp -d /tmp/nurvoice-meet.XXXXXX)
TAG=${WORK##*.}
SINK=nv_meet_sink_$TAG   # feeds the test microphone
MIC=nv_meet_mic_$TAG
DESK=nv_meet_desk_$TAG   # the "loudspeakers" the test apps play into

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
overlay = false
snippet_paste = false
unload_after_secs = 30
gpu_idle_threshold_pct = 0
memo_now_max_secs = 600   # every gespräch here is transcribed at once
vault_dir = "$WORK/vault"
EOF

# the second daemon: the speaker model and the test keyboard for a schnipsel
DIAR_SET=${DIAR_SET:-$HOME/.cache/nurvoice-diar/set}
SPEAKER_MODEL=${SPEAKER_MODEL:-$HOME/.cache/nurvoice-diar/models/sortformer}
cp "$WORK/config.toml" "$WORK/config2.toml"
cat >>"$WORK/config.toml" <<EOF
speaker_model = "$WORK/no-speaker-model"
EOF
cat >>"$WORK/config2.toml" <<EOF
speaker_model = "$SPEAKER_MODEL"
hotkey_snippet = "ctrl+alt+space"
EOF

export ROOT ST BIN WORK SINK DESK TAG WORD_SHORT WORD_MEMO DIAR_SET SPEAKER_MODEL
export LANG=$ASR_LOCALE LC_ALL= LC_MESSAGES= LANGUAGE=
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
fail() { echo "FAIL: $*"; echo "--- daemon log ---"; cat "$WORK/daemon.log" "$WORK/daemon2.log" 2>/dev/null; exit 1; }
pass() { echo "PASS: $*"; }
export NURVOICE_SOCKET=$WORK/nurvoice.sock
ctl() { "$BIN/nurvoicectl" "$@"; }
# a test app: plays a clip into the loudspeaker sink under its own name
app() { pw-play --target "$DESK" -P "{ application.name = \"$1\" }" "$ST/wav/$2.wav"; }
say() { pw-play --target "$SINK" "$ST/wav/$1.wav"; }

RUST_LOG=info NURVOICE_DATA_DIR="$WORK/data" NURVOICE_CONFIG="$WORK/config.toml" NURVOICE_DEVICE_FILTER="no such keyboard $TAG" \
  NURVOICE_SOUND_SINK="$DESK" "$BIN/nurvoiced" >"$WORK/daemon.log" 2>&1 &
D=$!
PIDS+=("$D")
for _ in $(seq 300); do grep -q "nurvoiced ready" "$WORK/daemon.log" && break; sleep 0.1; done
grep -q "nurvoiced ready" "$WORK/daemon.log" || fail "daemon did not start"
pass "daemon up on its own socket"
# per thread: id, name, context switches (wakeups)
# not next to config.toml: the daemon watches that folder, and the test would wake it
mkdir -p "$WORK/threads"
threads() {
  for t in /proc/$D/task/*; do
    # a thread may end between the listing and the read
    c=$(cat "$t/comm" 2>/dev/null) && n=$(awk '/ctxt_switches/ {s+=$2} END {print s}' "$t/status" 2>/dev/null) && echo "${t##*/} $c $n"
  done
  true
}
threads >"$WORK/threads/start.txt"

# waits until the newest gespräch is transcribed; prints its id
wait_meeting() {
  for _ in $(seq 600); do
    r=$(ctl list 5 | python3 -I -c '
import json,sys
r=[x for x in json.load(sys.stdin) if x["kind"]=="meeting" and x["id"]>int(sys.argv[1])]
print(r[0]["status"], r[0]["id"]) if r else print("none 0")' "$1")
    [ "${r%% *}" = done ] && { echo "${r#* }"; return 0; }
    [ "${r%% *}" = failed ] && { echo "$r"; return 1; }
    sleep 0.2
  done
  echo "$r"; return 1
}
newest() { ctl list 5 | python3 -I -c 'import json,sys; print(max([x["id"] for x in json.load(sys.stdin) if x["kind"]=="meeting"] or [0]))'; }
text_of() { ctl transcripts "$1" | python3 -I -c 'import json,sys; print(json.load(sys.stdin)[-1]["text"])'; }
# app names whose streams are linked into the gespräch's app capture right now
linked_apps() {
  pw-dump | python3 -I -c '
import json,sys
objs = json.load(sys.stdin)
nodes = {o["id"]: o["info"]["props"] for o in objs if o.get("type") == "PipeWire:Interface:Node" and o.get("info")}
apps = set()
for o in objs:
    if o.get("type") != "PipeWire:Interface:Link" or not o.get("info"): continue
    i = o["info"]
    into, out = nodes.get(i["input-node-id"], {}), nodes.get(i["output-node-id"], {})
    if into.get("node.name", "").startswith("nurvoice-rec-") and out.get("media.class") == "Stream/Output/Audio":
        apps.add(out.get("application.name", "?"))
print(" ".join(sorted(apps)))'
}

# 1) the app list names both test apps while they play; first use: whole desktop, no names
app TestCall s04 & A1=$!
app OtherApp s07 & A2=$!
sleep 1
ctl apps >"$WORK/apps.json"
wait $A1 $A2
python3 -I -c '
import json,sys
apps = {a["id"]: a for a in json.load(open(sys.argv[1]))}
assert "TestCall" in apps and "OtherApp" in apps, apps
assert apps["TestCall"]["streams"] == 1 and apps["TestCall"]["name"] == "TestCall", apps["TestCall"]
assert not any(a.startswith("nurvoice") or a == "NurVoice" for a in apps), apps
' "$WORK/apps.json" || fail "app list: $(cat "$WORK/apps.json")"
ctl meeting-defaults >"$WORK/defaults.json"
python3 -I -c '
import json,sys
d = json.load(open(sys.argv[1]))
assert d["source"] == {"type": "desktop"} and d["names"] == [] and d["app_capture"] is True, d
assert d["consent_key"] == "meeting.consent" and d["consent_text"] and d["my_name"] is None and d["my_name_key"] == "meeting.me", d
' "$WORK/defaults.json" || fail "defaults: $(cat "$WORK/defaults.json")"
pass "apps that play are listed (TestCall, OtherApp); first defaults: whole desktop, no names, consent note"

# 2) a gespräch with TestCall as the other side: OtherApp plays at the same
#    time and must not be recorded; the transcript names both speakers
prev=$(newest)
ctl meeting-start app:TestCall Sam || fail "meeting-start"
sleep 0.5
ctl status >"$WORK/status.json"
python3 -I -c '
import json,sys
s = json.load(open(sys.argv[1]))
m = s["meeting"]
assert s["meeting_recording"] and m["source"] == {"type": "app", "id": "TestCall"} and m["names"] == ["Sam"], m
assert m["echo_cancel"] is True and m["consent_key"] == "meeting.consent", m
' "$WORK/status.json" || fail "status: $(cat "$WORK/status.json")"
say s02
app TestCall s04 & A1=$!
app OtherApp s07 & A2=$!
sleep 1.5
LINKED=$(linked_apps)
wait $A1 $A2
sleep 0.5
ctl meeting-stop || fail "meeting-stop"
[ "$LINKED" = TestCall ] || fail "streams linked into the gespräch: '$LINKED'"
ID=$(wait_meeting "$prev") || fail "gespräch not transcribed: $ID"
T=$(text_of "$ID")
printf -- '--- transcript %s ---\n%s\n---\n' "$ID" "$T"
python3 -I - "$T" "$WORK/data/nurvoice.db" "$ID" <<'PY' || fail "labelled transcript"
import json, os, re, sqlite3, sys
text, db, rid = sys.argv[1], sys.argv[2], int(sys.argv[3])
turns = re.findall(r"^\[(\d\d):(\d\d)\] ([^:]+): (.*)$", text, re.M)
assert turns, text
who = {name: " ".join(t for *_, n, t in turns if n == name).lower() for *_, name, _ in turns}
assert set(who) == {"Me", "Sam"}, who
assert os.environ["WORD_MEMO"].lower() in who["Me"], who            # s02 into the microphone
assert os.environ["WORD_SHORT"].lower() in who["Sam"], who        # s04 from TestCall
assert "pipeline" not in text.lower() and "unit test" not in text.lower(), "OtherApp was recorded"
first_me = next(int(m) * 60 + int(s) for m, s, n, _ in turns if n == "Me")
first_jonas = next(int(m) * 60 + int(s) for m, s, n, _ in turns if n == "Sam")
assert first_me < first_jonas, turns                                   # spoken first, before the app played
c = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
src = [json.loads(s) for (s,) in c.execute("SELECT source FROM tracks WHERE recording_id=? ORDER BY id", (rid,))]
assert len(src) == 2 and "Mic" in src[0] and src[1] == {"App": {"app": "TestCall"}}, src
(meta,) = c.execute("SELECT meeting FROM recordings WHERE id=?", (rid,)).fetchone()
assert json.loads(meta) == {"source": {"type": "app", "id": "TestCall"}, "me": None, "others": ["Sam"]}, meta
segs = json.loads(c.execute("SELECT segments FROM transcripts WHERE recording_id=? ORDER BY id DESC", (rid,)).fetchone()[0])
assert {s["side"] for s in segs} == {"me", "other"} and all(s["speaker"] in ("Me", "Sam") for s in segs), segs
PY
pass "gespräch with one app: only TestCall linked and recorded (OtherApp not), transcript labelled Me / Sam in time order"
grep -q "gespräch $ID: no speaker model at $WORK/no-speaker-model, one label for all voices" "$WORK/daemon.log" \
  || fail "without the speaker model the gespräch did not say so"
pass "without the speaker model: the other side keeps its one label (Sam), the log says why"
TWO_ID=$ID
NOTE=$(grep -rl "^id: $ID\$" "$WORK/vault" | head -1)
STEM=$(basename "$NOTE" .md)
[ -n "$NOTE" ] && grep -q '^\\\[00:[0-9][0-9]\] Sam: ' "$NOTE" && grep -qx "!\[\[$STEM\.ogg\]\]" "$NOTE" \
  || fail "note of the gespräch: $(cat "$NOTE" 2>/dev/null)"
MIX=$(find "$WORK/vault/audio" -name "$STEM.ogg"); TMIC=$(find "$WORK/vault/audio" -name "$STEM mic.ogg"); TAPP=$(find "$WORK/vault/audio" -name "$STEM app.ogg")
[ -n "$MIX" ] && [ -n "$TMIC" ] && [ -n "$TAPP" ] || fail "mix and tracks of the gespräch in the note folder"
# both sides speak here: where a track is loud, the mix is about as loud
python3 -I -c '
import math, struct, subprocess, sys
def pcm(p):
    b = subprocess.run(["ffmpeg", "-v", "quiet", "-i", p, "-f", "s16le", "-ac", "1", "-ar", "16000", "-"], capture_output=True, check=True).stdout
    return struct.unpack("<%dh" % (len(b) // 2), b)
mix, mic, app = (pcm(p) for p in sys.argv[1:4])
win = 1600
def db(s, i): w = s[i:i + win]; return 20 * math.log10(max(1e-9, math.sqrt(sum(x * x for x in w) / max(1, len(w))) / 32768))
n = min(len(mix), len(mic), len(app))
for name, t in (("microphone", mic), ("app", app)):
    loud = [i for i in range(0, n - win, win) if db(t, i) > -45]
    assert loud, f"{name}: no loud part"
    gap = sum(db(mix, i) - db(t, i) for i in loud) / len(loud)
    print(f"mix level: {name} {len(loud)} loud windows, mix minus track {gap:+.1f} dB")
    assert gap > -3, f"{name} is missing in the mix ({gap:.1f} dB)"
' "$MIX" "$TMIC" "$TAPP" || fail "level check of the mixed gespräch"
pass "note folder: the gespräch with speaker lines, one mixed file embedded (both sides in it by level), the tracks next to it"

# 3) the shortcut's start: the last source with the names remembered for it;
#    the app ends mid-gespräch and comes back: silence in between, both parts
#    transcribed at their time, and the track as long as the microphone
prev=$ID
ctl meeting-start || fail "meeting-start without arguments"
sleep 0.3
ctl status | python3 -I -c 'import json,sys; m=json.load(sys.stdin)["meeting"]; assert m["source"]["id"]=="TestCall" and m["names"]==["Sam"], m' \
  || fail "the start without arguments did not take the last source and names"
app TestCall s00
sleep 4
app TestCall s08
sleep 0.5
ctl meeting-stop
ID=$(wait_meeting "$prev") || fail "gespräch with a pause not transcribed: $ID"
T=$(text_of "$ID")
printf -- '--- transcript %s ---\n%s\n---\n' "$ID" "$T"
grep -q "gespräch: stream .* of TestCall ended; silence until it plays again" "$WORK/daemon.log" || fail "app end not seen"
python3 -I - "$T" "$WORK/data" "$ID" <<'PY' || fail "app gone and back"
import glob, math, re, struct, subprocess, sys
text, data, rid = sys.argv[1], sys.argv[2], int(sys.argv[3])
turns = [(int(m) * 60 + int(s), n, t.lower()) for m, s, n, t in re.findall(r"^\[(\d\d):(\d\d)\] ([^:]+): (.*)$", text, re.M)]
sam = [(at, t) for at, n, t in turns if n == "Sam"]
assert sam and "garden furniture" in " ".join(t for _, t in sam) and "dentist" in " ".join(t for _, t in sam), turns
assert not [n for _, n, _ in turns if n != "Sam"], ("only the app spoke", turns)
def pcm(path):
    raw = subprocess.check_output(["ffmpeg", "-v", "quiet", "-i", path, "-f", "s16le", "-ac", "1", "-ar", "16000", "-"])
    return struct.unpack("<%dh" % (len(raw) // 2), raw)
mic, = glob.glob(f"{data}/audio/*/*/{rid:06d}-0.opus")
other, = glob.glob(f"{data}/audio/*/*/{rid:06d}-1.opus")
m, o = pcm(mic), pcm(other)
assert abs(len(m) - len(o)) < 0.3 * 16000, (len(m), len(o))
# 100 ms windows of the app track above -45 dBFS: sound; the two clips with the pause between
win = 1600
loud = [i / 10 for i in range(len(o) // win) if math.sqrt(sum(x * x for x in o[i * win:(i + 1) * win]) / win) > 32768 * 10 ** (-45 / 20)]
first = loud[0]
gap = max((b - a, a, b) for a, b in zip(loud, loud[1:]))
assert 3.5 <= gap[0] <= 6.0, ("the 4 s pause between the clips, plus their own quiet ends", gap)
assert 4.5 <= gap[1] - first <= 6.5, ("s00 speaks for about 5 s", first, gap)
print(f"app track {len(o) / 16000:.2f} s, microphone {len(m) / 16000:.2f} s; sound from {first:.1f} s, "
      f"pause {gap[1]:.1f}-{gap[2]:.1f} s, sound again until {loud[-1] + 0.1:.1f} s")
PY
pass "app ended mid-gespräch and came back: recording went on with silence, both parts at their time, tracks in step"

# 4) loudspeaker echo: the other side's sentence reaches the microphone too;
#    echo cancellation and the duplicate filter keep it once, under the other side
prev=$ID
ctl meeting-start desktop Chef || fail "meeting-start desktop"
sleep 0.5
pw-play --target "$DESK" "$ST/wav/s09.wav" & P1=$!
pw-play --target "$SINK" "$ST/wav/s09.wav" & P2=$!
wait $P1 $P2
sleep 0.5
ctl meeting-stop
ID=$(wait_meeting "$prev") || fail "echo gespräch not transcribed: $ID"
T=$(text_of "$ID")
printf -- '--- transcript %s ---\n%s\n---\n' "$ID" "$T"
grep -q "gespräch started: other side desktop, 1 name(s), echo cancellation on" "$WORK/daemon.log" || fail "echo cancellation not on"
python3 -I -c '
import sys
# Whisper writes "rollback" or "roll-back" depending on how much silence comes
# before the sentence: 4 to 15 ms more or less flip it, and where the capture
# starts within the cycle of the sound server varies that much from run to run
t = sys.argv[1].lower().replace("roll-back", "rollback")
assert t.count("rollback") == 1, t
assert "] chef:" in t and "] me:" not in t.split("rollback")[0][-200:].split("\n")[-1], t
' "$T" || fail "the loudspeaker's sentence is not exactly once, under Chef: $T"
DROPPED=$(grep -o "transcribed gespräch $ID .* \([0-9]*\) echo(es)" "$WORK/daemon.log" | grep -o '[0-9]* echo' | cut -d' ' -f1)
pass "loudspeaker echo: the sentence once, under the other side (echo cancellation on, ${DROPPED:-0} duplicate(s) dropped by the filter)"

# 4b) the whole desktop without NurVoice's own sound: the start sound plays
#     into the loudspeaker sink, a player program called nurvoice-ui plays a
#     tone there throughout, TestCall speaks from 2.5 s and OtherApp, a new
#     stream, starts when TestCall is done. A recorder on the sink hears all of it;
#     the desktop track has both apps and neither the start sound nor the tone.
prev=$ID
mkdir -p "$WORK/bin"
ln -sf "$(command -v pw-cat)" "$WORK/bin/nurvoice-ui"
python3 -I - "$WORK/tone.wav" <<'PY'
import math, struct, sys, wave
rate, secs = 48000, 20
with wave.open(sys.argv[1], "wb") as f:
    f.setnchannels(1); f.setsampwidth(2); f.setframerate(rate)
    f.writeframes(b"".join(struct.pack("<h", int(8000 * math.sin(2 * math.pi * 1000 * i / rate))) for i in range(int(rate * secs))))
PY
pw-record --target "$DESK" -P '{ stream.capture.sink=true }' --rate 16000 --channels 1 "$WORK/desk-heard.wav" & REC=$!
for _ in $(seq 100); do [ "$(stat -c %s "$WORK/desk-heard.wav" 2>/dev/null || echo 0)" -gt 9600 ] && break; sleep 0.05; done
ctl meeting-start desktop Chef || fail "meeting-start desktop (without NurVoice)"
sleep 0.3
"$WORK/bin/nurvoice-ui" --playback --target "$DESK" -P '{ application.name = "Wiedergabe" }' "$WORK/tone.wav" & U=$!
sleep 2.2
app TestCall s04 & A1=$!
sleep 1.5
LINKED1=$(linked_apps)
wait $A1
app OtherApp s07 & A2=$!
sleep 1.5
LINKED2=$(linked_apps)
wait $A2
kill -INT "$U"; wait "$U" 2>/dev/null || true
sleep 0.5
ctl meeting-stop
sleep 0.3
kill -INT "$REC"; wait "$REC" 2>/dev/null || true
[ "$LINKED1 / $LINKED2" = "TestCall / OtherApp" ] || fail "streams linked into the desktop track: '$LINKED1 / $LINKED2' (nurvoice-ui must not be, each app while it plays)"
ID=$(wait_meeting "$prev") || fail "desktop gespräch not transcribed: $ID"
T=$(text_of "$ID")
printf -- '--- transcript %s ---\n%s\n---\n' "$ID" "$T"
grep -q "gespräch: stream .* of OtherApp appeared" "$WORK/daemon.log" || fail "OtherApp, started mid-gespräch, was not linked"
python3 -I - "$T" "$WORK/data" "$ID" "$WORK/desk-heard.wav" <<'PY' || fail "desktop track without NurVoice"
import glob, math, os, struct, subprocess, sys
text, data, rid, heard = sys.argv[1], sys.argv[2], int(sys.argv[3]), sys.argv[4]
low = text.lower()
assert os.environ["WORD_SHORT"].lower() in low and ("pipeline" in low or "unit test" in low), ("both apps in the transcript", text)
assert "] me:" not in low, text
def pcm(path):
    raw = subprocess.check_output(["ffmpeg", "-v", "quiet", "-i", path, "-f", "s16le", "-ac", "1", "-ar", "16000", "-"])
    return struct.unpack("<%dh" % (len(raw) // 2), raw)
def db(x):
    return 20 * math.log10(max(1e-9, math.sqrt(sum(v * v for v in x) / max(1, len(x))) / 32768))
def tone(x):
    # level of 1 kHz (Goertzel) in dBFS of a sine's amplitude
    k = 2 * math.cos(2 * math.pi * 1000 / 16000)
    s1 = s2 = 0.0
    for v in x:
        s1, s2 = v + k * s1 - s2, s1
    p = s1 * s1 + s2 * s2 - k * s1 * s2
    return 20 * math.log10(max(1e-9, 2 * math.sqrt(max(p, 0)) / len(x) / 32768))
desk, = glob.glob(f"{data}/audio/*/*/{rid:06d}-1.opus")
d, h = pcm(desk), pcm(heard)
win = 1600
loud = lambda x, th: [i / 10 for i in range(len(x) // win) if db(x[i * win:(i + 1) * win]) > th]
# the sink got the start sound right at the start and the tone throughout
hl = loud(h, -45)
assert hl and hl[0] < 0.6, ("the recorder on the sink heard no start sound", hl[:5])
assert tone(h[int(0.8 * 16000):int(2.4 * 16000)]) > -20, "the tone of nurvoice-ui did not play into the sink"
# the desktop track: silence until TestCall, no tone at any time, both apps
first = loud(d, -60)
head = db(d[:int(2.4 * 16000)])
print(f"desktop track {len(d) / 16000:.2f} s: first sound at {first[0] if first else None} s, level before {head:.1f} dBFS, "
      f"1 kHz tone {tone(d):.1f} dBFS (on the sink {tone(h[int(0.8 * 16000):int(2.4 * 16000)]):.1f})")
assert first and first[0] >= 2.4, ("NurVoice sound on the desktop track before the first app", first[:5])
assert head < -70, ("start sound or tone on the desktop track", head)
assert tone(d) < -50, ("the tone of nurvoice-ui is on the desktop track", tone(d))
assert db(d[int(3.0 * 16000):int(5.0 * 16000)]) > -40, "TestCall is missing on the desktop track"
assert db(d[-int(5.0 * 16000):]) > -40, "OtherApp is missing on the desktop track"
PY
pass "whole desktop: both apps recorded (OtherApp from its first sound mid-gespräch); the start sound and the player of nurvoice-ui reached the sink but not the desktop track"

# 5) remembered names per source; forgetting them
ctl meeting-defaults app:TestCall | python3 -I -c '
import json,sys
d = json.load(sys.stdin)
assert d["names"] == ["Sam"] and d["source"]["id"] == "TestCall", d
assert d["recent"][:2] == ["Chef", "Sam"] and d["remembered"] == {"app:TestCall": ["Sam"], "desktop": ["Chef"]}, d' \
  || fail "remembered names"
ctl meeting-defaults | python3 -I -c 'import json,sys; d=json.load(sys.stdin); assert d["source"]=={"type":"desktop"} and d["names"]==["Chef"], d' \
  || fail "the last source is the desktop now"
ctl forget-names app:TestCall
ctl meeting-defaults app:TestCall | python3 -I -c 'import json,sys; d=json.load(sys.stdin); assert d["names"]==[] and d["recent"]==["Chef"], d' \
  || fail "forget one source"
ctl forget-names
ctl meeting-defaults | python3 -I -c 'import json,sys; d=json.load(sys.stdin); assert d["remembered"]=={} and d["recent"]==[] and d["source"]=={"type":"desktop"}, d' \
  || fail "forget all"
# 5a) nothing of the gespräche is left in PipeWire while the daemon idles
#     (no node of the daemon's process: no capture, no echo cancellation)
left=$(pw-dump | python3 -I -c '
import json,sys
print(" ".join(o["info"]["props"].get("node.name","") for o in json.load(sys.stdin)
  if o.get("type")=="PipeWire:Interface:Node" and o.get("info")
  and str(o["info"]["props"].get("application.process.id")) == sys.argv[1]))' "$D")
[ -z "$left" ] || fail "PipeWire nodes left: $left"
# the note folder writes the last notes and sees its own writes first
sleep 5
threads >"$WORK/threads/a.txt"; sleep 10; threads >"$WORK/threads/b.txt"
python3 -I - "$WORK/threads/start.txt" "$WORK/threads/a.txt" "$WORK/threads/b.txt" <<'PY' || fail "the daemon does not idle after the gespräche"
import sys
# "tid name with spaces count"
read = lambda f: {p[0]: (" ".join(p[1:-1]), int(p[-1])) for p in (l.split() for l in open(f)) if len(p) >= 3}
start, a, b = map(read, sys.argv[1:])
new = sorted(n for t, (n, _) in b.items() if t not in start)
woke = {f"{b[t][0]}": b[t][1] - a[t][1] for t in b if t in a and b[t][1] != a[t][1]}
print(f"threads at start {len(start)}, now {len(b)}; new since start: {new or 'none'}; wakeups in 10 s: {woke or 'none'}")
assert not woke, woke
PY
pass "after the gespräche: no capture or echo-cancellation node left, no thread of the daemon wakes in 10 s"
kill "$D"; wait "$D" 2>/dev/null || true
python3 -I -c '
import sqlite3,sys
c = sqlite3.connect(f"file:{sys.argv[1]}?mode=ro", uri=True)
v = c.execute("SELECT value FROM meta WHERE key=?", ("meeting_names",)).fetchone()
assert v and "Sam" not in v[0] and "Chef" not in v[0], v' "$WORK/data/nurvoice.db" || fail "forgotten names still stored"
pass "names remembered per source and suggested (Sam for TestCall, Chef for the desktop); forgetting one source and all"

# 6) speakers of the other side
if [ ! -f "$DIAR_SET/en-3spk-plain.wav" ] || ! ls "$SPEAKER_MODEL"/*.onnx >/dev/null 2>&1; then
  echo "SKIP: speaker separation (no conversation set in $DIAR_SET or no model in $SPEAKER_MODEL, see tests/voice/SOURCE.txt)"
  exit 0
fi
# three voices for two minutes: the set's en-3spk plain and overlap one after the other
python3 -I - "$DIAR_SET" "$WORK" <<'PY'
import sys, wave
src, out = sys.argv[1], sys.argv[2]
frames, rttm, at = b"", [], 0.0
for name in ("en-3spk-plain", "en-3spk-overlap"):
    with wave.open(f"{src}/{name}.wav") as w:
        assert (w.getframerate(), w.getnchannels(), w.getsampwidth()) == (16000, 1, 2)
        frames += w.readframes(w.getnframes())
        n = w.getnframes() / 16000
    for line in open(f"{src}/{name}.rttm"):
        p = line.split()
        rttm.append(f"SPEAKER three 1 {float(p[3]) + at:.3f} {p[4]} <NA> <NA> {p[7]} <NA> <NA>")
    at += n
with wave.open(f"{out}/three.wav", "wb") as w:
    w.setnchannels(1); w.setsampwidth(2); w.setframerate(16000); w.writeframes(frames)
open(f"{out}/three.rttm", "w").write("\n".join(rttm) + "\n")
print(f"three voices: {at:.1f} s, {len(rttm)} turns")
PY
coproc KBD { "$BIN/fake-kbd" "$TAG"; }
PIDS+=("$KBD_PID")
read -r line <&"${KBD[0]}"; echo "fake keyboard: $line"
kbd() { echo "$*" >&"${KBD[1]}"; }
RUST_LOG=info NURVOICE_DATA_DIR="$WORK/data" NURVOICE_CONFIG="$WORK/config2.toml" NURVOICE_DEVICE_FILTER="NurVoice selftest kbd $TAG" \
  NURVOICE_SOUND_SINK="$DESK" "$BIN/nurvoiced" >"$WORK/daemon2.log" 2>&1 &
D=$!
PIDS+=("$D")
for _ in $(seq 300); do grep -q "nurvoiced ready" "$WORK/daemon2.log" && break; sleep 0.1; done
grep -q "nurvoiced ready" "$WORK/daemon2.log" || fail "second daemon did not start"
kbd "grabbed?"; read -r g <&"${KBD[0]}"; [ "$g" = grabbed ] || fail "test keyboard not grabbed"
threads >"$WORK/threads/2-start.txt"
prev=$(newest)
ctl meeting-start desktop || fail "meeting-start for three voices"
sleep 0.5
say s02
pw-play --target "$DESK" -P '{ application.name = "Konferenz" }' "$WORK/three.wav"
sleep 0.5
ctl meeting-stop
# while the speakers are separated, a schnipsel: it stops that run like a long transcription
for _ in $(seq 2400); do grep -q "separating the speakers of gespräch" "$WORK/daemon2.log" && break; sleep 0.05; done
grep -q "separating the speakers of gespräch" "$WORK/daemon2.log" || fail "the speaker separation did not start"
kbd down ctrl; kbd down alt; kbd down space
say s03 & S=$!
sleep 0.6
kbd up space; kbd up alt; kbd up ctrl
wait $S
ID=$(wait_meeting "$prev") || fail "gespräch with three voices not transcribed: $ID"
SPID=$(grep -o "separating the speakers of gespräch $ID .* in process [0-9]*" "$WORK/daemon2.log" | head -1 | grep -o '[0-9]*$')
grep -q "long transcription yields to a dictation" "$WORK/daemon2.log" || fail "the schnipsel did not interrupt the speaker separation"
grep -q "speaker separation of gespräch $ID aborted; process $SPID ended" "$WORK/daemon2.log" || fail "speaker separation not aborted"
grep -q "transcription $ID aborted, back in the queue" "$WORK/daemon2.log" || fail "gespräch not requeued"
SID=$(ctl list 10 | python3 -I -c 'import json,sys; print(max(x["id"] for x in json.load(sys.stdin) if x["kind"]=="snippet"))')
ls_=$(grep -n "transcribed $SID " "$WORK/daemon2.log" | head -1 | cut -d: -f1)
lm=$(grep -n "transcribed gespräch $ID " "$WORK/daemon2.log" | head -1 | cut -d: -f1)
[ -n "$ls_" ] && [ -n "$lm" ] && [ "$ls_" -lt "$lm" ] || fail "schnipsel not transcribed before the gespräch"
[ "$(ctl transcripts "$ID" | python3 -I -c 'import json,sys; print(len(json.load(sys.stdin)))')" = 1 ] || fail "the aborted run left a version"
pass "a schnipsel interrupts the speaker separation (process $SPID ended), the gespräch is requeued and finished after it"
SPID=$(grep -o "separating the speakers of gespräch $ID .* in process [0-9]*" "$WORK/daemon2.log" | tail -1 | grep -o '[0-9]*$')
grep -q "speakers of gespräch $ID: 3 voice(s), .* process $SPID ended" "$WORK/daemon2.log" || fail "the separation did not find three voices"
[ ! -e "/proc/$SPID" ] || fail "the separation's process $SPID still runs"
for p in $(pgrep -P "$D"); do
  tr '\0' ' ' <"/proc/$p/cmdline" 2>/dev/null | grep -q sortformer && fail "a separation child is left: $p"
done
T=$(text_of "$ID")
printf -- '--- transcript %s ---\n%s\n---\n' "$ID" "$(printf '%s' "$T" | head -12)"
ctl transcripts "$ID" >"$WORK/three.json"
python3 -I - "$T" "$WORK/three.json" "$WORK" "$BIN/diar-score" <<'PY' || fail "three voices"
import json, re, subprocess, sys
text, js, work, score = sys.argv[1:5]
turns = re.findall(r"^\[(\d+:\d\d)\] ([^:]+): (.*)$", text, re.M)
names = {n for _, n, _ in turns}
assert names == {"Me", "Speaker 1", "Speaker 2", "Speaker 3"}, names
v = json.load(open(js))[-1]
def rttm(path, segs):
    with open(path, "w") as f:
        for s in segs:
            f.write(f"SPEAKER three 1 {s[0] / 1000:.3f} {(s[1] - s[0]) / 1000:.3f} <NA> <NA> {s[2]} <NA> <NA>\n")
rttm(f"{work}/hyp.rttm", [(s["start_ms"], s["end_ms"], f"v{s['speaker']}") for s in v["speakers"]])
rttm(f"{work}/hyp-text.rttm", [(s["start_ms"], s["end_ms"], f"v{s['voice']}") for s in v["segments"] if s["side"] == "other" and s.get("voice") is not None])
# the desktop track starts with the gespräch; the voices follow the sentence into the microphone
d = json.loads(subprocess.check_output([score, f"{work}/three.rttm", f"{work}/hyp.rttm", "--search", "15"]))
t = json.loads(subprocess.check_output([score, f"{work}/three.rttm", f"{work}/hyp-text.rttm", "--search", "15"]))
print(f"speaker separation on the recorded desktop track: DER {d['der'] * 100:.2f} % (missed {d['missed']:.2f} s, false alarm {d['false_alarm']:.2f} s, "
      f"confusion {d['confusion']:.2f} s of {d['total']:.1f} s; shift {d['shift_s']} s), {d['hyp_speakers']} voices for {d['ref_speakers']}")
print(f"transcript segments by voice: confusion {t['confusion'] / max(t['total'], 1e-9) * 100:.2f} % of the speech (DER with the ASR's segment bounds {t['der'] * 100:.1f} %)")
assert d["hyp_speakers"] == 3 and d["ref_speakers"] == 3, d
# the measurement report: 0.0 % (plain) and 0.28 % (overlap) for these two, 0.1 % for three voices pooled
assert d["der"] <= 0.005, d
assert t["confusion"] <= 0.01 * t["total"], t
PY
python3 -I -c '
import json, sqlite3, sys
c = sqlite3.connect(f"file:{sys.argv[1]}?mode=ro", uri=True)
m = json.loads(c.execute("SELECT meeting FROM recordings WHERE id=?", (int(sys.argv[2]),)).fetchone()[0])
vs = m["voices"]
assert len(vs) == 3 and all(0 <= v["clip_start_ms"] < v["clip_end_ms"] <= v["clip_start_ms"] + 8000 and v["talk_ms"] > 5000 for v in vs), vs
print("voices:", [(v["clip_start_ms"], v["clip_end_ms"], v["talk_ms"]) for v in vs])' "$WORK/data/nurvoice.db" "$ID" || fail "voices with their clips"
pass "three voices on the other side: Speaker 1-3 in the transcript, DER of the separation within the report, a clip per voice"

# names given afterwards: transcript, note file and the remembered names follow
ctl speakers "$ID" me=Mia voices=Anna,Ben,Carla >/dev/null || fail "speakers"
T=$(text_of "$ID")
python3 -I -c '
import re, sys
names = {n for n in re.findall(r"^\[\d+:\d\d\] ([^:]+): ", sys.argv[1], re.M)}
assert names == {"Mia", "Anna", "Ben", "Carla"}, names' "$T" || fail "renamed transcript: $T"
NOTE=$(grep -rl "^id: $ID\$" "$WORK/vault" | head -1)
for _ in $(seq 50); do grep -q '^\\\[[0-9:]*\] Carla: ' "$NOTE" 2>/dev/null && break; sleep 0.1; done
grep -q '^\\\[[0-9:]*\] Carla: ' "$NOTE" && ! grep -q "Speaker [123]" "$NOTE" || fail "note file not renamed: $(head -40 "$NOTE")"
ctl meeting-defaults desktop | python3 -I -c 'import json,sys; d=json.load(sys.stdin); assert {"Anna","Ben","Carla"} <= set(d["names"]) and d["recent"][:3] == ["Anna","Ben","Carla"], d' \
  || fail "names given afterwards not remembered"
ctl speakers "$ID" voices=Anna,Ben,Carla,Dora >/dev/null 2>&1 && fail "a fourth name for three voices was taken"
# a gespräch of two tracks without voices: the user and the other side as one
ctl speakers "$TWO_ID" me=Alex others=Samuel >/dev/null || fail "speakers of the two-track gespräch"
T2=$(text_of "$TWO_ID")
python3 -I -c '
import re, sys
names = {n for n in re.findall(r"^\[\d+:\d\d\] ([^:]+): ", sys.argv[1], re.M)}
assert names == {"Alex", "Samuel"}, names' "$T2" || fail "renamed two-track transcript: $T2"
NOTE2=$(grep -rl "^id: $TWO_ID\$" "$WORK/vault" | head -1)
for _ in $(seq 50); do grep -q '^\\\[00:[0-9][0-9]\] Samuel: ' "$NOTE2" 2>/dev/null && break; sleep 0.1; done
grep -q '^\\\[00:[0-9][0-9]\] Samuel: ' "$NOTE2" || fail "note of the two-track gespräch not renamed"
pass "names given afterwards (three voices; me and the other side of a two-track gespräch): transcript, note file, remembered for the source"

# a new version of the same audio takes the stored speakers, the names stay
ctl retranscribe "$ID" >/dev/null || fail "retranscribe"
for _ in $(seq 600); do [ "$(ctl transcripts "$ID" | python3 -I -c 'import json,sys; print(len(json.load(sys.stdin)))')" = 2 ] && break; sleep 0.2; done
grep -q "transcribed gespräch $ID .* 3 voice(s) told apart on the other side (speakers of an earlier version)" "$WORK/daemon2.log" || fail "new version ran the separation again"
python3 -I -c '
import re, sys
names = {n for n in re.findall(r"^\[\d+:\d\d\] ([^:]+): ", sys.argv[1], re.M)}
assert names == {"Mia", "Anna", "Ben", "Carla"}, names' "$(text_of "$ID")" || fail "names lost in the new version"
pass "a new version keeps the voices and their names without running the model again"

# idle again: the transcription child goes after unload_after_secs, then no thread wakes
for _ in $(seq 400); do grep -q "unloaded after" "$WORK/daemon2.log" && break; sleep 0.1; done
sleep 5
threads >"$WORK/threads/2-a.txt"; sleep 10; threads >"$WORK/threads/2-b.txt"
python3 -I - "$WORK/threads/2-start.txt" "$WORK/threads/2-a.txt" "$WORK/threads/2-b.txt" <<'PY' || fail "the daemon does not idle after the speaker separation"
import sys
read = lambda f: {p[0]: (" ".join(p[1:-1]), int(p[-1])) for p in (l.split() for l in open(f)) if len(p) >= 3}
start, a, b = map(read, sys.argv[1:])
# the history of the card's load runs on for a while after a job and ends by itself
woke = {f"{b[t][0]}": b[t][1] - a[t][1] for t in b if t in a and b[t][1] != a[t][1] and b[t][0] != "gpu-history"}
print(f"second daemon: threads at start {len(start)}, now {len(b)}; wakeups in 10 s: {woke or 'none'}")
assert not woke, woke
PY
[ -z "$(pgrep -P "$D")" ] || fail "a child of the daemon is left: $(pgrep -a -P "$D")"
pass "after the speaker separation: no child left, no thread of the daemon wakes in 10 s"
kill "$D"; wait "$D" 2>/dev/null || true
if [ -n "${NV_KEEP_ARCHIVE:-}" ]; then
  rm -rf "$NV_KEEP_ARCHIVE"; mkdir -p "$NV_KEEP_ARCHIVE"
  cp -a "$WORK/data" "$WORK/vault" "$NV_KEEP_ARCHIVE/"
  echo "$ID $TWO_ID" >"$NV_KEEP_ARCHIVE/ids"
  echo "archive kept in $NV_KEEP_ARCHIVE (gespräch with voices $ID, with two tracks $TWO_ID)"
fi

INNER
