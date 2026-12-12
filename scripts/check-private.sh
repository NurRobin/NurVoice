#!/usr/bin/env bash
# Fails when files contain something private: addresses of a home network,
# personal home paths, identifiers of an issue tracker nobody outside can
# resolve, and every word of a private list (names of people, hosts, other
# projects, a mail domain, ...).
#
# The private list is not part of the repository, because the list itself
# would tell what it protects. It is read from, in this order:
#   $PRIVATE_WORDS             the list as text (CI: a repository secret)
#   $NURVOICE_PRIVATE_WORDS    path to a file with the list
#   <git common dir>/info/private-words
# One extended regular expression per line, matched case-insensitively;
# empty lines and lines starting with # are skipped. Without a list only the
# generic checks run, and the script says so.
#
#   scripts/check-private.sh              the files tracked by git
#   scripts/check-private.sh --cached     what is staged
#   scripts/check-private.sh --tree REV   the tree of a commit (for snapshots)
#
# A hit prints file:line:text. Test data uses neutral names (Alex, Sam, Mia),
# examples use the reserved domains *.example and the documentation
# addresses 192.0.2.0/24.
set -euo pipefail
cd "$(dirname "$0")/.."

args=(-n -I --no-color)
rev=()
case "${1:-}" in
  --cached) args+=(--cached) ;;
  --tree) rev=("${2:?--tree needs a revision}") ;;
  '') ;;
  *) echo "usage: $0 [--cached | --tree REV]" >&2; exit 2 ;;
esac
# THIRD-PARTY-LICENSES.md is generated and names the authors of other projects
exclude=(-- . ':!scripts/check-private.sh' ':!Cargo.lock' ':!**/Cargo.lock' ':!THIRD-PARTY-LICENSES.md')
# CLA.md has to name the legal entity the contributor grants rights to, so only
# the word list skips it; the address, path and tracker-key checks still apply
word_exclude=("${exclude[@]}" ':!CLA.md')

# generic, safe to publish: private IPv4 range of home routers, the shared
# range overlay networks hand out (100.64.0.0/10), home paths other than the
# neutral ones of the tests (Linux, macOS, Windows), file URLs into a home.
# A range written as a network (192.168.0.0/16, 100.64.0.0/10) and its first
# host names no machine and passes. 10.0.0.0/8 and 172.16.0.0/12 are not
# checked: tests and container examples are full of them.
generic='\b192\.168\.(?!0\.0/16)[0-9]+\.[0-9]+'
generic+='|\b100\.(6[4-9]|[7-9][0-9]|1[01][0-9]|12[0-7])\.(?<!100\.64\.)[0-9]+\.[0-9]+|\b100\.64\.(?!0\.[01]\b)[0-9]+\.[0-9]+'
generic+='|/home/(?!(alex|tester|user|u|a)\b)[a-z_][a-z0-9_-]*|file:///home/'
generic+='|[/\\]Users[/\\](?!(alex|tester|user|u|a|r|x|Max|Shared|Public|Default)\b)[A-Za-z_][A-Za-z0-9_.-]*'
# case-sensitive: issue tracker keys such as the ones a work ledger hands out
keys='\b(PAIN|REQ|KN|DEC|TASK|IDEA|FEAT|PKG)-[0-9]+\b|\bAC-[0-9]+\.[0-9]+\b'

list=""
if [ -n "${PRIVATE_WORDS:-}" ]; then
  list=$PRIVATE_WORDS
elif [ -n "${NURVOICE_PRIVATE_WORDS:-}" ]; then
  list=$(cat "$NURVOICE_PRIVATE_WORDS")
else
  f="$(git rev-parse --git-common-dir)/info/private-words"
  [ -f "$f" ] && list=$(cat "$f")
fi
words=$(printf '%s\n' "$list" | sed -e 's/[[:space:]]*$//' -e '/^[[:space:]]*#/d' -e '/^[[:space:]]*$/d' | paste -sd'|' -)

hits=0
if git grep "${args[@]}" -P "$generic" "${rev[@]}" "${exclude[@]}"; then hits=1; fi
if git grep "${args[@]}" -E "$keys" "${rev[@]}" "${exclude[@]}"; then hits=1; fi
if [ -n "$words" ]; then
  # a CI log is public: there only the files are named, not the lines with the word
  word_args=("${args[@]}")
  [ -n "${GITHUB_ACTIONS:-}" ] && word_args+=(-l)
  if git grep "${word_args[@]}" -i -E "$words" "${rev[@]}" "${word_exclude[@]}"; then hits=1; fi
else
  echo "check-private: no private word list (PRIVATE_WORDS, NURVOICE_PRIVATE_WORDS or .git/info/private-words); generic checks only" >&2
fi

if [ "$hits" = 1 ]; then
  echo "check-private: private content found (see above)" >&2
  exit 1
fi
echo "check-private: nothing private found${words:+ ($(printf '%s' "$words" | tr '|' '\n' | wc -l) private words)}"
