#!/usr/bin/env bash
# Runs the Linux jobs of the GitHub workflows locally with act (nektos/act)
# in Docker, to see whether they pass before GitHub runs them.
#
#   scripts/ci-local.sh linux [JOB...]   .github/workflows/linux.yml, one job after
#                                        the other (default: private licenses packages;
#                                        act runs a job's `needs` first, so packages
#                                        brings test along). Job server (the nurvoice-server
#                                        .deb and lean image, server-packages.yml) runs its
#                                        amd64 leg only (act has no arm64 runner and no
#                                        systemd: tests/server-systemd.sh covers that); it
#                                        runs as workflow_dispatch, since the job skips push.
#   scripts/ci-local.sh release          release.yml dry run: version, linux, arch
#                                        for tag $CI_TAG (default v<Cargo version>-rc1)
#
# What is tested is the committed HEAD: it is cloned into $CI_LOCAL_DIR/src
# first (uncommitted changes are not part of the run). A git worktree cannot
# be copied into a container as it is, its .git is a link to elsewhere.
#
# Images (act-only, the GitHub runners have more tools preinstalled):
#   ubuntu-22.04  catthehacker/ubuntu:act-22.04
#   ubuntu-24.04  catthehacker/ubuntu:act-24.04
#   release job arch: nurvoice-ci-local/archlinux-node, archlinux:base-devel plus
#   nodejs; GitHub mounts its own node into job containers, act does not, and
#   download-/upload-artifact are node actions.
#
# Nothing is published: release.yml runs from a copy without the jobs windows
# (needs a Windows runner) and draft (creates the GitHub release), and act gets
# no GITHUB_TOKEN. The copy also drops the version job's check that the run
# was started on the tag itself. In that copy actions/checkout loses its `ref: TAG`, so act
# uses the local clone instead of cloning the tag from GitHub; HEAD stands in
# for the tag. Artifacts land in $CI_LOCAL_DIR/artifacts.
#
# Swatinem/rust-cache talks to act's own cache server, which keeps its data in
# ~/.cache/actcache (several GB after test and packages; delete it freely).
#
# Environment: CI_LOCAL_DIR (default ~/.cache/nurvoice-ci-local), CI_CPUS
# (CPUs per job container, default 10), CI_TAG (release only).
# Needs act >= 0.2.98 and Docker.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
mode=${1:-linux}
shift || true
dir=${CI_LOCAL_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/nurvoice-ci-local}
cpus=${CI_CPUS:-10}
command -v act >/dev/null || { echo "missing act (https://github.com/nektos/act/releases)" >&2; exit 1; }

src=$dir/src
# act numbers every run 1, so artifacts of an earlier run would mix in
rm -rf "$src" "$dir/artifacts"
mkdir -p "$dir/artifacts"
git clone -q --no-hardlinks "$root" "$src"
git -C "$src" checkout -q "$(git -C "$root" rev-parse HEAD)"

for img in catthehacker/ubuntu:act-22.04 catthehacker/ubuntu:act-24.04; do
  docker image inspect "$img" >/dev/null 2>&1 || docker pull "$img"
done

common=(
  -P ubuntu-22.04=catthehacker/ubuntu:act-22.04
  -P ubuntu-24.04=catthehacker/ubuntu:act-24.04
  --pull=false
  --rm
  --artifact-server-path "$dir/artifacts"
  --container-options "--cpus=$cpus"
)

case $mode in
linux)
  jobs=("$@")
  [ ${#jobs[@]} -gt 0 ] || jobs=(private licenses packages)
  red=()
  for j in "${jobs[@]}"; do
    echo "=== linux.yml: $j"
    # -j runs this job alone; packages does not wait for test here
    extra=()
    event=push
    if [ "$j" = server ]; then
      # the job runs for pull_request and workflow_dispatch only: with `push` act
      # skips it and calls that green
      event=workflow_dispatch
      extra=(--matrix arch:amd64)
      # act copies the local clone only for a bare actions/checkout (as in the
      # release dry run below): drop its `with` in the throwaway clone
      python3 -I - "$src/.github/workflows/server-packages.yml" <<'PY'
import re, sys
p = sys.argv[1]
s = open(p).read()
s = re.sub(r"(uses: actions/checkout@[^\n]*\n)        with:\n          ref: [^\n]*\n          persist-credentials: false\n", r"\1", s)
open(p, "w").write(s)
PY
    fi
    if [ "$j" = server ]; then
      # act's artifact server cannot take actions/upload-artifact v7, so the job always
      # ends red at that step; it is green here when the steps before it all ran
      log=$dir/server.log
      (cd "$src" && act "$event" -W .github/workflows/linux.yml -j "$j" "${common[@]}" "${extra[@]}") 2>&1 | tee "$log" || true
      ok=1
      for step in "Lean release build and .deb" "The program starts here and answers /health" "Image"; do
        grep -q "Success - Main $step" "$log" || { echo "=== server: step \"$step\" did not run or failed"; ok=0; }
      done
      if [ "$ok" = 1 ]; then echo "=== $j: green (up to the artifact upload)"; else echo "=== $j: RED"; red+=("$j"); fi
    elif (cd "$src" && act "$event" -W .github/workflows/linux.yml -j "$j" "${common[@]}" "${extra[@]}"); then
      echo "=== $j: green"
    else
      echo "=== $j: RED"; red+=("$j")
    fi
  done
  [ ${#red[@]} = 0 ] || { echo "red: ${red[*]}"; exit 1; }
  ;;
release)
  version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$src/Cargo.toml" | head -1)
  tag=${CI_TAG:-v$version-rc1}
  docker build -q -t nurvoice-ci-local/archlinux-node - <<'EOF'
FROM archlinux:base-devel
RUN pacman -Syu --noconfirm --needed nodejs && pacman -Scc --noconfirm
EOF
  wf=$dir/release-local.yml
  python3 -I - "$src/.github/workflows/release.yml" "$wf" <<'PY'
import sys, yaml
w = yaml.safe_load(open(sys.argv[1]))
# yaml reads the key "on" as True
w["on"] = w.pop(True)
# server: the nurvoice-server packages and images (ARM, full, compat) are not a
# job for this machine; `linux server` runs the amd64 part
for j in ("windows", "draft", "server"):
    del w["jobs"][j]
w["jobs"]["arch"]["container"] = "nurvoice-ci-local/archlinux-node"
# the run is started by workflow_dispatch on HEAD, not on the tag: drop the
# guard that insists on github.ref == refs/tags/TAG (it holds on GitHub)
v = w["jobs"]["version"]
v["steps"] = [s for s in v["steps"] if not s.get("name", "").startswith("The run is on the tag")]
# act copies the local clone (HEAD stands in for the tag) only for a bare
# actions/checkout; with a ref it would clone from GitHub
for job in w["jobs"].values():
    for step in job.get("steps", []):
        if step.get("uses", "").startswith("actions/checkout"):
            step.pop("with", None)
yaml.safe_dump(w, open(sys.argv[2], "w"), sort_keys=False)
PY
  cp "$wf" "$src/.github/workflows/release-local.yml"
  echo "=== release.yml without windows and draft, tag $tag"
  (cd "$src" && act workflow_dispatch -W .github/workflows/release-local.yml \
     --input tag="$tag" "${common[@]}")
  ls -l "$dir/artifacts"/*/* 2>/dev/null || true
  ;;
*) echo "usage: $0 linux [JOB...] | release" >&2; exit 2 ;;
esac
