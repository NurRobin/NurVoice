#!/usr/bin/env bash
# Fails when code of ggml or whisper.cpp has an AVX2, FMA or BMI2 instruction, which
# a build for CPUs without them (CPU_BASELINE=ivybridge in deploy/server/Dockerfile:
# AVX and F16C only) would stop at with an illegal instruction.
#
#   packaging/server/check-baseline.sh FILE...
#
# FILE is best a static library or object that whisper-rs-sys builds (libggml*.a,
# libwhisper.a under target/release/build/whisper-rs-sys-*/out): it holds the
# engine's code and nothing else, and its function names survive any strip. The
# Dockerfile runs it that way, before linking. A finished program works too, as
# long as it is not stripped: then only functions called ggml* or whisper* count,
# because the ONNX Runtime linked into the same program has such instructions on
# purpose behind its own CPU check. It is an error when no engine code is found at
# all (stripped program, wrong file): green would mean nothing.
set -euo pipefail
[ $# -gt 0 ] || { echo "usage: check-baseline.sh FILE..." >&2; exit 2; }
status=0
for f in "$@"; do
  case $f in
    *.a|*.o) engine=all ;;
    *) engine=named ;;
  esac
  report=$(objdump -d --no-show-raw-insn "$f" | awk -v engine="$engine" '
    /^[0-9a-f]+ <.*>:$/ { fn = $2; counted = (engine == "all" || fn ~ /ggml|whisper/); if (counted) funcs++; next }
    counted && /[[:space:]](vfn?m(add|sub)[0-9a-z]*|vperm(d|ps|q|2i128)|vinserti128|vextracti128|vpgather[a-z]*|vpbroadcast[a-z]|shlx|shrx|sarx|rorx|bzhi|pdep|pext|mulx)[[:space:]]/ { hits++; if (hits <= 20) print fn " " $0; next }
    counted && /[[:space:]]vp(add|sub|mul|and|or|xor|cmp|min|max|abs|sll|srl|sra|shuf|unpck|pack|mov|blend|madd|sad|avg)[a-z0-9]*[[:space:]].*%ymm/ { hits++; if (hits <= 20) print fn " " $0 }
    END { printf "functions %d\nhits %d\n", funcs, hits }')
  funcs=$(sed -n 's/^functions //p' <<<"$report")
  hits=$(sed -n 's/^hits //p' <<<"$report")
  if [ "${funcs:-0}" -eq 0 ]; then
    echo "check-baseline: no engine code (ggml, whisper) found in $f: stripped, or the wrong file" >&2
    status=1
  elif [ "${hits:-0}" -gt 0 ]; then
    echo "check-baseline: AVX2, FMA or BMI2 in $f ($hits instructions, first 20):" >&2
    grep -v '^functions \|^hits ' <<<"$report" >&2
    status=1
  else
    echo "check-baseline: $f: $funcs functions, no AVX2, FMA or BMI2 instruction"
  fi
done
exit $status
