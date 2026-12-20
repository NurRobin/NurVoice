#!/usr/bin/env bash
# Fails when a program built for CPU_BASELINE=ivybridge (deploy/server/Dockerfile)
# has an AVX2, FMA or BMI2 instruction in the code of ggml or whisper.cpp, which an
# Ivy Bridge processor (AVX, F16C, no AVX2) would stop at with an illegal
# instruction. The ONNX Runtime linked into the same program has such
# instructions on purpose, behind its own CPU check, so only functions named
# ggml* or whisper* count.
#
#   packaging/server/check-baseline.sh nurvoice-asr-cpu
set -euo pipefail
bin=${1:?usage: check-baseline.sh PROGRAM}
hits=$(objdump -d --no-show-raw-insn "$bin" | awk '
  /^[0-9a-f]+ <.*>:$/ { fn = $2 }
  fn ~ /ggml|whisper/ && $0 ~ /[[:space:]](vfn?m(add|sub)[0-9a-z]*|vperm(d|ps|q|2i128)|vinserti128|vextracti128|vpgather[a-z]*|vpbroadcast[a-z]|shlx|shrx|sarx|rorx|bzhi|pdep|pext|mulx)[[:space:]]/ { print fn " " $0 }
  fn ~ /ggml|whisper/ && $0 ~ /[[:space:]]vp(add|sub|mul|and|or|xor|cmp|min|max|abs|sll|srl|sra|shuf|unpck|pack|mov|blend|madd|sad|avg)[a-z0-9]*[[:space:]].*%ymm/ { print fn " " $0 }
')
if [ -n "$hits" ]; then
  echo "AVX2, FMA or BMI2 in the engine of a build for older CPUs:" >&2
  echo "$hits" | sed -n 1,20p >&2
  echo "($(echo "$hits" | wc -l) instructions)" >&2
  exit 1
fi
echo "check-baseline: no AVX2, FMA or BMI2 instruction in ggml or whisper.cpp of $bin"
