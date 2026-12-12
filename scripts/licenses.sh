#!/usr/bin/env bash
# The licenses of the Rust libraries in the shipped programs:
#   THIRD-PARTY-LICENSES.md                       every license text with its copyright
#                                                 notices; the packages ship it
#   crates/nurvoice-ui/lizenzen/bibliotheken.tsv  license<TAB>crate names, the list on
#                                                 the settings page "licenses"
# and `cargo deny check licenses`, which fails on any license deny.toml does
# not allow (all of them can be combined with AGPL-3.0-or-later).
#
# Usage: scripts/licenses.sh           write both files, then check
#        scripts/licenses.sh --check   only compare them with a fresh run (CI)
# Needs cargo-about 0.9 (--features cli) and cargo-deny on PATH.
set -euo pipefail
cd "$(dirname "$0")/.."
check=${1:-}
for t in cargo-about cargo-deny; do
  command -v "$t" >/dev/null || { echo "missing $t (cargo install --locked $t)" >&2; exit 1; }
done

cargo deny check licenses

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
about() { cargo about generate --all-features -c packaging/licenses/about.toml "packaging/licenses/$1" -o "$2"; }
about full.hbs "$work/full.md"
about summary.hbs "$work/raw.tsv"
# one line per license id, each crate once, sorted
python3 -I - "$work/raw.tsv" "$work/bibliotheken.tsv" <<'PY'
import sys
groups = {}
for line in open(sys.argv[1], encoding="utf-8"):
    lid, _, names = line.rstrip("\n").partition("\t")
    if lid:
        groups.setdefault(lid, set()).update(names.split())
with open(sys.argv[2], "w", encoding="utf-8") as f:
    for lid in sorted(groups, key=lambda k: (-len(groups[k]), k)):
        f.write(lid + "\t" + " ".join(sorted(groups[lid])) + "\n")
PY

full=THIRD-PARTY-LICENSES.md
list=crates/nurvoice-ui/lizenzen/bibliotheken.tsv
if [ "$check" = --check ]; then
  red=0
  cmp -s "$work/full.md" "$full" || { echo "RED: $full is out of date, run scripts/licenses.sh"; red=1; }
  cmp -s "$work/bibliotheken.tsv" "$list" || { echo "RED: $list is out of date, run scripts/licenses.sh"; red=1; }
  [ $red = 0 ] && echo "licenses: lists up to date"
  exit $red
fi
mkdir -p "$(dirname "$list")"
cp "$work/full.md" "$full"
cp "$work/bibliotheken.tsv" "$list"
echo "wrote $full and $list"
