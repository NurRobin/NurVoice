#!/usr/bin/env bash
# The AppImage replaces itself (crates/nurvoice-ui/src/update.rs) against a
# local release server, with a throwaway signing key (a debug build takes it
# from NV_UPDATE_SCHLUESSEL; a release build knows only the built-in key).
# The "AppImages" are shell scripts: the app runs with APPIMAGE pointing at
# the old one, as the AppImage runtime starts it.
#
#   one click (NV_UPDATE_TUN=jetzt): the file is replaced by the signed new
#     one in one rename, keeps its name, is executable, the new one is
#     started and the old app quits
#   automatic (update_auto): the same without a click
#   a changed file on the server, a signature of another key: the old file
#     stays untouched, nothing is started, the page names the reason
#
# Invisible: nested KWin, private D-Bus, own HOME, config and data folder,
# no daemon (an unreachable service counts as idle).
# Usage: tests/appimage-update.sh
# Needs: cargo build -p nurvoice-ui (debug), rsign or minisign, python3.
set -euo pipefail
cd "$(dirname "$0")/.."
source tests/guard.sh
drop_gpu_lock
trap_signals
export BIN=${NURVOICE_BIN:-$PWD/target/debug} GUARD=$PWD/tests/guard.sh LIB=$PWD/tests/perf-lib.sh
[ -x "$BIN/nurvoice-ui" ] || { echo "missing $BIN/nurvoice-ui (cargo build -p nurvoice-ui)"; exit 1; }
WORK=$(mktemp -d /tmp/nurvoice-appimage.XXXXXX)
export WORK TAG=aiu-${WORK##*.}
trap 'rc=$?; if [ $rc -eq 0 ]; then rm -rf "$WORK"; else echo "logs kept in $WORK"; fi' EXIT

# signing: the throwaway keys of this run
sign() {  # $1 key, $2 dir, $3 version
  if command -v rsign >/dev/null; then
    rsign sign -W -s "$1" -x "$2/SHA256SUMS.minisig" -t "nurvoice version=$3" "$2/SHA256SUMS" >/dev/null
  else
    minisign -S -s "$1" -m "$2/SHA256SUMS" -x "$2/SHA256SUMS.minisig" -t "nurvoice version=$3" </dev/null >/dev/null
  fi
}
genkey() {  # $1 name
  if command -v rsign >/dev/null; then
    rsign generate -W -p "$WORK/$1.pub" -s "$WORK/$1.key" >/dev/null 2>&1
  else
    minisign -G -W -p "$WORK/$1.pub" -s "$WORK/$1.key" >/dev/null
  fi
}
genkey good
genkey other
export NV_UPDATE_SCHLUESSEL=$(sed -n 2p "$WORK/good.pub")
arch=$(uname -m)
new=NurVoice-9.9.0-$arch.AppImage
# the new "AppImage": notes that it was started, by whom and with what
release() {  # $1 dir, $2 key, $3 content tag
  mkdir -p "$1"
  printf '#!/bin/sh\necho "%s $*" >>"%s/started"\n' "$3" "$WORK" >"$1/$new"
  (cd "$1" && sha256sum "$new" >SHA256SUMS)
  sign "$WORK/$2.key" "$1" 9.9.0
}
release "$WORK/srv/good" good new-9.9.0
release "$WORK/srv/changed" good new-9.9.0
echo 'tampered' >>"$WORK/srv/changed/$new"
release "$WORK/srv/other" other new-9.9.0

cat >"$WORK/server.py" <<'PY'
import http.server, json, os, sys
root, portfile = sys.argv[1], sys.argv[2]
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        base = "http://127.0.0.1:%d" % self.server.server_address[1]
        parts = self.path.strip("/").split("/")
        if len(parts) == 2 and parts[1] == "releases":
            d = parts[0]
            assets = [{"name": n, "size": os.path.getsize(os.path.join(root, d, n)),
                       "url": f"{base}/{d}/f/{n}", "browser_download_url": f"{base}/{d}/f/{n}"}
                      for n in sorted(os.listdir(os.path.join(root, d)))]
            body = json.dumps([{"tag_name": "v9.9.0", "name": "NurVoice v9.9.0", "draft": False,
                                "html_url": f"{base}/{d}/page", "assets": assets}]).encode()
        elif len(parts) == 3 and parts[1] == "f":
            p = os.path.join(root, parts[0], parts[2])
            if not os.path.isfile(p):
                self.send_response(404); self.end_headers(); return
            body = open(p, "rb").read()
        else:
            self.send_response(404); self.end_headers(); return
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def log_message(self, *a):
        pass
s = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
open(portfile, "w").write(str(s.server_address[1]))
s.serve_forever()
PY

dbus-run-session -- bash <<'INNER'
set -euo pipefail
source "$GUARD"
source "$LIB"
trap_signals
PIDS=()
trap 'for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; end_jobs; end_bus_helpers' EXIT
mkdir -p "$WORK/home"
export HOME=$WORK/home XDG_CONFIG_HOME=$WORK/home/.config XDG_DATA_HOME=$WORK/home/.local/share XDG_CACHE_HOME=$WORK/home/.cache
export NURVOICE_SOCKET=$WORK/missing.sock NURVOICE_SOUND_SINK=nv_aiu_no_such_sink TMPDIR=$WORK/tmp
mkdir -p "$TMPDIR"
nested_kwin 1400 1100
headless_check
python3 -I "$WORK/server.py" "$WORK/srv" "$WORK/port" &
PIDS+=("$!")
for _ in $(seq 50); do [ -s "$WORK/port" ] && break; sleep 0.1; done
URL=http://127.0.0.1:$(cat "$WORK/port")
red=0
ok() { echo "ok   $*"; }
fail() { echo "RED: $*"; red=1; }
apps=$WORK/apps
mkdir -p "$apps"

# $1 case, $2 server dir, $3 extra config, the rest: env for the app
run() {
  local name=$1 dir=$2 extra=$3
  shift 3
  export NURVOICE_DATA_DIR=$WORK/data-$name NURVOICE_CONFIG=$WORK/config-$name.toml
  printf 'ui_language = "en"\nnotify = false\nsounds = false\nsetup_done = true\nupdate_check = true\nupdate_channel = "stable"\nupdate_url = "%s/%s/releases"\n%s' "$URL" "$dir" "$extra" >"$NURVOICE_CONFIG"
  old=$apps/NurVoice-$name-$(uname -m).AppImage
  printf '#!/bin/sh\necho old\n' >"$old"
  chmod 755 "$old"
  rm -f "$WORK/started"
  env APPIMAGE="$old" NV_ASSISTENT=nie "$@" "$BIN/nurvoice-ui" >"$WORK/ui-$name.log" 2>&1 &
  local p=$!
  for _ in $(seq 100); do kill -0 "$p" 2>/dev/null || break; sleep 0.1; done
  if kill -0 "$p" 2>/dev/null; then
    sleep 1
    spectacle -b -n -f -o "$WORK/$name.png" >/dev/null 2>&1 || true
    kill "$p" 2>/dev/null || true
    echo running
  else
    echo quit
  fi
  wait "$p" 2>/dev/null || true
}

replaced() {  # $1 case, $2 how the app ended
  local name=$1 how=$2 old=$apps/NurVoice-$1-$(uname -m).AppImage
  [ "$how" = quit ] && ok "the old app quit" || fail "the old app still ran"
  cmp -s "$old" "$WORK/srv/good/NurVoice-9.9.0-$(uname -m).AppImage" && ok "the AppImage is the new one, same name" || fail "not replaced: $(head -c 60 "$old")"
  [ -x "$old" ] && ok "and executable" || fail "not executable"
  [ "$(ls -A "$apps" | grep -c update || true)" = 0 ] && ok "no copy left next to it" || fail "leftovers: $(ls -A "$apps")"
  for _ in $(seq 30); do [ -s "$WORK/started" ] && break; sleep 0.1; done
  grep -q '^new-9.9.0' "$WORK/started" 2>/dev/null && ok "the new AppImage was started" || fail "the new one did not start"
  grep -q 'update: .* verified' "$WORK/ui-$name.log" && ok "signature and checksum checked" || fail "no 'verified' in the log"
}

echo "== one click"
replaced one-click "$(run one-click good "" NV_UPDATE_TUN=jetzt)"
echo "== automatic"
replaced automatic "$(run automatic good "update_auto = true
")"

for c in changed other; do
  echo "== $c"
  how=$(run "$c" "$c" "" NV_UPDATE_TUN=jetzt NV_EINSTELLUNGEN=1 NV_EINST_ZU=updates NV_GROESSE=1360x1100)
  old=$apps/NurVoice-$c-$(uname -m).AppImage
  [ "$how" = running ] && ok "the app keeps running" || fail "the app quit"
  [ "$(cat "$old")" = "$(printf '#!/bin/sh\necho old')" ] && ok "the old AppImage is untouched" || fail "the AppImage changed"
  [ ! -s "$WORK/started" ] && ok "nothing was started" || fail "something started: $(cat "$WORK/started")"
  case $c in
    changed) grep -q 'checksum does not match' "$WORK/ui-$c.log" && ok "refused: checksum" || fail "no checksum refusal in the log" ;;
    other) grep -q 'signature does not match' "$WORK/ui-$c.log" && ok "refused: signature" || fail "no signature refusal in the log" ;;
  esac
  [ -z "$(find "$WORK/data-$c/update" -type f 2>/dev/null)" ] && ok "no download left behind" || fail "left: $(find "$WORK/data-$c/update" -type f)"
  [ "$(stat -c %a "$WORK/data-$c/update")" = 700 ] && ok "the download folder is private" || fail "download folder mode $(stat -c %a "$WORK/data-$c/update")"
done
exit $red
INNER
