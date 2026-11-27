#!/usr/bin/env bash
# Removes what scripts/install.sh and scripts/install-ui.sh put into the home
# directory: the programs in ~/.local/bin (with nurvoice-libs and the ONNX
# Runtime provider libraries), the systemd user unit, the autostart entry,
# the launcher entry and the icon. Then asks whether the archive, the models
# and the settings go too; the answer that keeps them is the default.
#
#   scripts/uninstall.sh            ask
#   scripts/uninstall.sh --yes      no questions, keep archive, models, settings
#   scripts/uninstall.sh --purge    no questions, delete those as well
#   scripts/uninstall.sh --dry-run  only print what would be removed
#
# Keyboard access set up from the app (nurvoice-keyboard-access) is taken
# back with packaging/linux/nurvoice-keyboard-revoke: the rule and module
# entry under /etc and the ACLs, through sudo unless run as root; the group
# nurvoice goes too after a yes (--purge: yes, --yes: it stays).
#
# A .deb, pacman or AppImage installation is removed by its own tool; this
# script leaves /usr alone.
set -euo pipefail

mode=ask dry=0
for a in "$@"; do
  case $a in
    -y|--yes) mode=keep ;;
    --purge) mode=purge ;;
    -n|--dry-run) dry=1 ;;
    -h|--help) sed -n '2,20p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "unknown option: $a (see --help)" >&2; exit 2 ;;
  esac
done
# without a terminal nobody can answer: keep the data
[ "$mode" = ask ] && [ ! -t 0 ] && mode=keep

bin=$HOME/.local/bin
config_home=${XDG_CONFIG_HOME:-$HOME/.config}
data=${XDG_DATA_HOME:-$HOME/.local/share}/nurvoice
cache=${XDG_CACHE_HOME:-$HOME/.cache}/nurvoice
unit=$HOME/.config/systemd/user/nurvoiced.service

rm_path() {
  local p
  for p in "$@"; do
    [ -e "$p" ] || [ -L "$p" ] || continue
    echo "remove $p"
    [ "$dry" = 1 ] || rm -rf -- "$p"
  done
}

ask() { # ask "question" -> 0 = yes (delete)
  case $mode in
    keep) return 1 ;;
    purge) return 0 ;;
  esac
  local r
  read -r -p "$1 [y/N] " r || return 1
  [[ $r == [yY]* ]]
}

# Stop the service only if the user manager runs it from the unit file that
# is about to go; with another HOME (or a packaged unit in /usr) it is not ours.
if [ -f "$unit" ] && command -v systemctl >/dev/null; then
  loaded=$(systemctl --user show -p FragmentPath --value nurvoiced.service 2>/dev/null || true)
  if [ "$loaded" = "$unit" ]; then
    echo "stop and disable nurvoiced.service"
    [ "$dry" = 1 ] || systemctl --user disable --now nurvoiced.service || true
    reload=1
  fi
fi

rm_path "$bin/nurvoiced" "$bin/nurvoice-asr" "$bin"/nurvoice-asr-{cpu,cuda,vulkan} "$bin/nurvoice-ui" "$bin/nurvoicectl" \
  "$bin/nurvoice-keyboard-access" "$HOME/.local/lib/nurvoice" \
  "$bin/nurvoice-libs" "$bin/libonnxruntime_providers_shared.so" "$bin/libonnxruntime_providers_cuda.so"
rm_path "$unit" "$HOME"/.config/systemd/user/*.wants/nurvoiced.service
rm_path "$config_home/autostart/nurvoiced.desktop" "$config_home/autostart/nurvoice.desktop"
rm_path "$HOME/.local/share/applications/nurvoice.desktop" \
  "$HOME/.local/share/icons/hicolor/scalable/apps/nurvoice.svg"
# the cuDNN download is only needed to install again
rm_path "$cache"

if [ "${reload:-0}" = 1 ] && [ "$dry" = 0 ]; then
  systemctl --user daemon-reload || true
fi
if [ "$dry" = 0 ]; then
  update-desktop-database "$HOME/.local/share/applications" 2>/dev/null || true
fi

if [ -d "$data" ]; then
  if ask "Delete the archive (recordings, transcripts, notes) in $data?"; then
    for p in "$data"/* "$data"/.[!.]*; do
      case ${p##*/} in models | models-bench) ;; *) rm_path "$p" ;; esac
    done
  fi
  if [ -d "$data/models" ] && ask "Delete the downloaded speech models in $data/models?"; then
    rm_path "$data/models" "$data/models-bench"
  fi
  [ "$dry" = 1 ] || rmdir "$data" 2>/dev/null || true
fi

if [ -d "$config_home/nurvoice" ] && ask "Delete the settings in $config_home/nurvoice and the AI API key?"; then
  rm_path "$config_home/nurvoice"
  # API keys live in the Secret Service under service "nurvoice"
  if command -v secret-tool >/dev/null; then
    echo "remove the API keys of service nurvoice from the keyring"
    [ "$dry" = 1 ] || secret-tool clear service nurvoice 2>/dev/null || true
  fi
fi

# keyboard access: only what nurvoice-keyboard-access wrote (marker line);
# a package's rule in /usr is the package's
revoke=$(cd "$(dirname "$0")/.." && pwd)/packaging/linux/nurvoice-keyboard-revoke
marked() { [ "$(head -n1 "$1" 2>/dev/null)" = "# written by nurvoice-keyboard-access; nurvoice-keyboard-revoke removes it" ]; }
if marked /etc/udev/rules.d/70-nurvoice.rules || marked /etc/modules-load.d/nurvoice.conf; then
  args=()
  if getent group nurvoice >/dev/null && [ ! -e /usr/lib/udev/rules.d/70-nurvoice.rules ] &&
    ask "Delete the group nurvoice (keyboard access) as well?"; then
    args=(--group)
  fi
  echo "take back keyboard access: $revoke ${args[*]}"
  if [ "$dry" = 1 ]; then
    :
  elif [ "$(id -u)" -eq 0 ]; then
    "$revoke" "${args[@]}"
  elif [ -t 0 ] && command -v sudo >/dev/null; then
    sudo "$revoke" "${args[@]}" || echo "not taken back; run: sudo $revoke ${args[*]}"
  else
    echo "needs root; run: sudo $revoke ${args[*]}"
  fi
fi

[ -d "$HOME/NurVoice" ] && echo "kept $HOME/NurVoice (your notes); delete it yourself if you want"
for f in /usr/bin/nurvoiced /usr/lib/nurvoice/nurvoiced; do
  if [ -e "$f" ]; then
    echo "a system package is installed as well ($f); remove it with your package manager"
    break
  fi
done
[ "$dry" = 1 ] && echo "dry run, nothing removed" || echo "NurVoice removed"
