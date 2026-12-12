#!/usr/bin/env bash
# Real socket, daemon, decoders, queue and archive. Only the ASR child is a stub.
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
test_daemon "$WORK/config.toml"
reject 'no speech model' "$file.wav"
printf x >"$WORK/ggml-default.bin"
reject 'missing.wav' "$WORK/missing.wav"
reject 'unknown-model' "$file.wav" --model unknown-model --keep
reject 'unsupported audio' "$WORK/config.toml" --keep
for ext in opus ogg m4a mp3 wav; do
  text=$(ctl transcribe "$file.$ext")
  [[ $text =~ ^stub:\ [1-9][0-9]*\ samples$ ]] || fail "$ext: $text"
  echo "PASS: $ext: $text"
done
[ "$(ctl list)" = '[]' ] || fail 'unexpected archive entry'
[ -z "$(find "$WORK/data/audio" -type f -print -quit)" ] || fail 'unexpected audio'
ctl transcribe "$file.wav" --lang de --model other --json --keep >"$WORK/kept.json"
ctl transcribe "$file.wav" --json >"$WORK/default.json"
ctl list >"$WORK/list.json"
ctl transcripts 1 >"$WORK/versions.json"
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
version, = load('versions')
assert version['segments'] == kept['segments'] and version['model'] == kept['model'] and version['params']['language'] == 'de', version
track, = (root / 'data/audio').rglob('*.opus')
assert track.read_bytes().startswith(b'OggS')
PY
grep -q 'model ggml-other loaded' "$WORK/daemon.log" || fail 'worker did not switch models'
ctl shutdown
wait "$D"
echo 'PASS: errors, JSON, per-job overrides, no archive by default, one memo with --keep'
INNER
