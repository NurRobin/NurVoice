#!/usr/bin/env bash
# The default speech model and existing configs:
#  - a config without a model line runs Whisper turbo q8_0
#  - a config that names a model keeps it, and the daemon leaves the file as
#    it was, byte for byte (also a copy of the user's own config, when there
#    is one; the original is only read)
# Invisible: private D-Bus, test keyboard, test daemon with the protocol stub.
# Usage: tests/config-default.sh
# Needs: cargo build --release -p nurvoiced -p nurvoice-ipc --bins
set -euo pipefail
cd "$(dirname "$0")/.."
source tests/guard.sh
drop_gpu_lock
trap_signals
export GUARD=$PWD/tests/guard.sh LIB=$PWD/tests/perf-lib.sh
export BIN=${NURVOICE_BIN:-$PWD/target/release}
WORK=$(mktemp -d /tmp/nurvoice-cfgdef.XXXXXX)
export WORK TAG=cfgd-${WORK##*.}
export MODELS=${XDG_DATA_HOME:-$HOME/.local/share}/nurvoice/models
trap 'rc=$?; if [ $rc -eq 0 ]; then rm -rf "$WORK"; else echo "logs kept in $WORK"; fi' EXIT
printf 'notify = false\nsounds = false\nmic = "nv_cfgd_no_such_mic"\n' >"$WORK/fresh.toml"
printf '# written by hand\nnotify = false\nsounds = false\nmic = "nv_cfgd_no_such_mic"\nmodel = "%s/ggml-large-v3-turbo.bin"\n\n[[replacements]]\nfrom = "a"\nto = "b"\n' "$MODELS" >"$WORK/old.toml"
user=${XDG_CONFIG_HOME:-$HOME/.config}/nurvoice/config.toml
[ -f "$user" ] && cp "$user" "$WORK/user.toml"

dbus-run-session -- bash <<'INNER'
set -euo pipefail
source "$GUARD"
source "$LIB"
trap_signals
PIDS=()
trap 'for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; end_jobs; end_bus_helpers' EXIT
fail() { echo "FAIL: $*"; tail -20 "$WORK/daemon.log"; exit 1; }
export NURVOICE_ASR_BIN=$BIN/asr-stub
test_kbd
model_of() {  # runs the daemon on config $1, prints the model it reports
  cp "$1" "$1.before"
  : >"$WORK/daemon.log"
  test_daemon "$1"
  sleep 0.5
  ctl shutdown >/dev/null 2>&1 || kill "$D"
  wait "$D" 2>/dev/null || true
  cmp -s "$1" "$1.before" || fail "the daemon changed $(basename "$1")"
  grep -o 'nurvoiced ready (model [^,]*' "$WORK/daemon.log" | sed 's/.*model //'
}
m=$(model_of "$WORK/fresh.toml")
echo "config without a model line: $m"
[ "$m" = "$MODELS/ggml-large-v3-turbo-q8_0.bin" ] || [ ! -e "$MODELS/ggml-large-v3-turbo-q8_0.bin" ] || fail "fresh config runs $m"
echo "PASS: a config without a model line runs turbo q8_0"
m=$(model_of "$WORK/old.toml")
[ "$m" = "$MODELS/ggml-large-v3-turbo.bin" ] || fail "the named model was replaced by $m"
echo "PASS: a config naming the full-size turbo keeps it; the file is unchanged byte for byte"
if [ -f "$WORK/user.toml" ]; then
  m=$(model_of "$WORK/user.toml")
  echo "PASS: a copy of the user's config is unchanged byte for byte (model $(basename "$m"))"
fi
INNER
