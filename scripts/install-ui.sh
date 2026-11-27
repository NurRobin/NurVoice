#!/usr/bin/env bash
# Builds the UI (crates/nurvoice-ui) and installs it as an app:
# ~/.local/bin/nurvoice-ui plus a launcher entry and icon.
set -euo pipefail
cd "$(dirname "$0")/.."
cargo build --profile release-ui --locked -p nurvoice-ui
install -Dm755 "${CARGO_TARGET_DIR:-target}/release-ui/nurvoice-ui" ~/.local/bin/nurvoice-ui
install -Dm644 dist/nurvoice.svg ~/.local/share/icons/hicolor/scalable/apps/nurvoice.svg
# the session's PATH often lacks ~/.local/bin (Plasma starts launchers with
# /usr/local/bin:/usr/bin:/bin), so the entry names the binary by full path
install -d ~/.local/share/applications
sed "s|^Exec=.*|Exec=\"$HOME/.local/bin/nurvoice-ui\"|" dist/nurvoice.desktop >~/.local/share/applications/nurvoice.desktop
chmod 644 ~/.local/share/applications/nurvoice.desktop
update-desktop-database ~/.local/share/applications 2>/dev/null || true
kbuildsycoca6 >/dev/null 2>&1 || true
echo "installed: NurVoice in the app launcher (~/.local/bin/nurvoice-ui)"
