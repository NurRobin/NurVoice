#!/usr/bin/env bash
# Real socket, daemon, decoders, queue and archive. The ASR and AI children are local stubs.
# Needs ffmpeg, python3 and cargo build --release -p nurvoiced -p nurvoice-ipc --bins.
set -euo pipefail
cd "$(dirname "$0")/.."
source tests/guard.sh
drop_gpu_lock
trap_signals
export BIN=${NURVOICE_BIN:-$PWD/target/release}
WORK=$(mktemp -d /tmp/nurvoice-transcribe.XXXXXX)
export WORK TAG=file-${WORK##*.}
trap 'rm -rf "$WORK"' EXIT

dbus-run-session -- bash <<'INNER'
set -euo pipefail
source tests/guard.sh
source tests/perf-lib.sh
trap_signals
trap 'end_jobs; end_bus_helpers' EXIT
headless_check
export XDG_DATA_HOME="$WORK/share" NURVOICE_ASR_BIN="$BIN/asr-stub"
models=$XDG_DATA_HOME/nurvoice/models
mkdir -p "$models"
printf x >"$models/ggml-other.bin"
cat >"$WORK/models.toml" <<'CATALOG'
[[model]]
id = "other"
label = "Other"
engine = "whisper"
repo = "test/other"
files = [{ name = "ggml-other.bin", size = 1 }]
CATALOG
cat >"$WORK/config.toml" <<CFG
model = "$WORK/ggml-default.bin"
language = "en"
use_gpu = false
notify = false
sounds = false
overlay = false
tray = false
snippet_paste = false
mic = "nv_file_no_such_mic"
gpu_idle_minutes = 0
gpu_idle_threshold_pct = 101
gpu_min_free_vram_mb = 0
vault_dir = "$WORK/vault"
[ai]
enabled = true
provider = "program"
command = "$BIN/ai-stub"
args = ["--model", "{model}"]
title_model = "title-test"
summary_model = "summary-test"
summary_min_words = 1
gpu_queue = true
CFG
fail() { echo "FAIL: $*" >&2; tail -30 "$WORK/daemon.log" >&2 || true; exit 1; }
reject() {
  local message=$1
  shift
  if ctl transcribe "$@" >"$WORK/out" 2>"$WORK/err"; then fail "accepted $*"; fi
  [ ! -s "$WORK/out" ] && grep -Fq "$message" "$WORK/err" || fail "expected $message, got $(<"$WORK/err")"
}
file="$WORK/voice message"
ffmpeg -nostdin -v error -f lavfi -i sine=frequency=440:sample_rate=16000:duration=1 \
  "$file.wav" -c:a libopus "$file.opus" -ac 2 -c:a libopus "$file.ogg" -c:a aac "$file.m4a" -c:a libmp3lame "$file.mp3"
reject 'nurvoiced not reachable' "$file.wav"
month=$WORK/data/audio/2026/01
mkdir -p "$month"
touch "$month/000001-0.opus.part" "$month/other.part"
export NURVOICE_AI_STUB_LOG=$WORK/ai.log
test_daemon "$WORK/config.toml"
[ ! -e "$month/000001-0.opus.part" ] && [ -f "$month/other.part" ] || fail 'partial track cleanup'
rm "$month/other.part"
reject 'no speech model' "$file.wav"
printf x >"$WORK/ggml-default.bin"
reject 'missing.wav' "$WORK/missing.wav"
reject 'unknown-model' "$file.wav" --model unknown-model --keep
reject 'unsupported audio' "$WORK/config.toml" --keep
truncate -s 65M "$WORK/large.wav"
reject '64 MiB' "$WORK/large.wav"
# A mono WAV two samples over the duration limit, below the byte limit.
python3 -I - "$WORK/long.wav" <<'PY'
import sys, wave
with wave.open(sys.argv[1], 'wb') as f:
    f.setparams((1, 2, 8000, 0, 'NONE', ''))
    f.writeframes(bytes((20 * 60 * 8000 + 2) * 2))
PY
reject '20 minutes' "$WORK/long.wav" --keep
for ext in opus ogg m4a mp3 wav; do
  text=$(ctl transcribe "$file.$ext")
  [[ $text =~ ^stub:\ [1-9][0-9]*\ samples$ ]] || fail "$ext: $text"
  echo "PASS: $ext: $text"
done
[ "$(ctl list)" = '[]' ] || fail 'unexpected archive entry'
[ -z "$(find "$WORK/data/audio" -type f -print -quit)" ] || fail 'unexpected audio'
[ ! -e "$WORK/ai.log" ] || fail 'unexpected AI notes'
ctl transcribe "$file.wav" --lang de --model other --json --keep >"$WORK/kept.json"
ctl transcribe "$file.wav" --json >"$WORK/default.json"
for _ in $(seq 100); do
  ctl list >"$WORK/list.json"
  grep -q '"ai_status":"done"' "$WORK/list.json" && break
  sleep 0.1
done
grep -q 'summary-test summary' "$WORK/ai.log" || fail 'missing automatic AI summary'
ctl transcripts 1 >"$WORK/versions.json"
ctl timeline 1 >"$WORK/timeline.json"
for station in queued loading transcribing done saved; do
  [ "$(grep -c "timeline rec=1 station=$station at_ms=" "$WORK/daemon.log")" = 1 ] || fail "missing or duplicate station: $station"
done
python3 -I - "$WORK" <<'PY'
import json, pathlib, sys
root = pathlib.Path(sys.argv[1])
def load(name):
    return json.loads((root / (name + '.json')).read_text())
kept, default = load('kept'), load('default')
assert kept['text'] == 'stub: 16000 samples' and kept['language'] == 'de' and kept['model'] == 'ggml-other', kept
assert default['language'] == 'en' and default['model'] == 'ggml-default', default
segment, = kept['segments']
assert segment['text'] == kept['text'] and 0 <= segment['start_ms'] < segment['end_ms'] <= 1000, segment
memo, = load('list')
assert memo['kind'] == 'memo' and memo['status'] == 'done' and memo['text'] == kept['text'], memo
assert memo['ai_status'] == 'done' and memo['summary']['overview'], memo
events = load('timeline')
assert [s['reason'] for s in events] == ['queued', 'loading', 'transcribing', 'done', 'saved'], events
assert all(set(s) == {'at_ms', 'reason'} for s in events)
version, = load('versions')
assert version['segments'] == kept['segments'] and version['model'] == kept['model'] and version['params']['language'] == 'de', version
track, = (root / 'data/audio').rglob('*.opus')
assert track.read_bytes().startswith(b'OggS')
PY
grep -q 'model ggml-other loaded' "$WORK/daemon.log" || fail 'worker did not switch models'
ctl shutdown
wait "$D"
echo 'PASS: limits, partial tracks, JSON, per-job overrides and one kept memo with AI notes'
# Interrupt a real connection during ASR. A second request must not wait
# for the first job's delay, nor may the first memo be filed or retried.
mv "$WORK/daemon.log" "$WORK/first.log"
export NURVOICE_STUB_DELAY_MS=15000
test_daemon "$WORK/config.toml"
NURVOICE_SOCKET="$WORK/nv.sock" "$BIN/nurvoicectl" transcribe "$file.wav" --keep >"$WORK/interrupted" &
client=$!
for _ in $(seq 100); do
  grep -q 'model ggml-default loaded' "$WORK/daemon.log" && break
  sleep 0.1
done
sleep 0.3
kill -TERM "$client"
wait "$client" || true
for _ in $(seq 100); do
  grep -q 'cancelled while it runs' "$WORK/daemon.log" && break
  sleep 0.1
done
grep -q 'cancelled while it runs' "$WORK/daemon.log" || fail 'client disconnect did not abort ASR'
start=$SECONDS
reject 'unsupported audio' "$WORK/config.toml"
(( SECONDS - start < 5 )) || fail 'file slot still blocked'
[ "$(ctl list | python3 -I -c 'import json,sys; print(len(json.load(sys.stdin)))')" = 1 ] || fail 'cancelled memo filed'
ctl shutdown
wait "$D"
echo 'PASS: disconnect cancels the running file job and releases the file slot'
INNER
