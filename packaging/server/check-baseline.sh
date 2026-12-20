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
    # What an Ivy Bridge processor (AVX, F16C) lacks, as objdump prints it (AT&T syntax):
    #  - FMA (vfmadd, vfmsub, vfnmadd, vfnmsub, vfmaddsub, vfmsubadd)
    #  - BMI1 and BMI2 (andn, bextr, blsi, blsmsk, blsr, bzhi, mulx, pdep, pext, rorx, sarx, shlx, shrx)
    #  - AVX2 with an xmm operand too: vpsllv/vpsrlv/vpsrav, vpmaskmov, vpblendd, vpbroadcast*,
    #    vpgather*/vgather*, and vbroadcastss/sd from a register
    #  - AVX2 on ymm only: vperm2i128, vpermd/q/pd/ps, vinserti128, vextracti128, vbroadcasti128,
    #    and every vp* integer instruction on ymm except vptest, vpermilps/pd and vperm2f128 (AVX)
    #  - AVX-512 (zmm, mask registers)
    function avx2(line) {
      if (line ~ /[[:space:]](vfm(add|sub)|vfnm(add|sub))[0-9a-z]*[[:space:]]/) return 1
      if (line ~ /[[:space:]](andn|bextr|blsi|blsmsk|blsr|bzhi|mulx|pdep|pext|rorx|sarx|shlx|shrx)[[:space:]]/) return 1
      if (line ~ /[[:space:]](vpsllv|vpsrlv|vpsrav|vpmaskmov|vpblendd|vpbroadcast|vpgather|vgather)[a-z0-9]*[[:space:]]/) return 1
      if (line ~ /[[:space:]]vbroadcast(ss|sd)[[:space:]]+%xmm/) return 1
      if (line ~ /[[:space:]](vperm2i128|vpermd|vpermq|vpermpd|vpermps|vinserti128|vextracti128|vbroadcasti128)[[:space:]]/) return 1
      if (line ~ /[[:space:]]vp[a-z0-9]+[[:space:]].*%ymm/ && line !~ /[[:space:]](vptest|vpermilp[sd]|vperm2f128)[[:space:]]/) return 1
      if (line ~ /%zmm|%k[0-7]/) return 1
      return 0
    }
    /^[0-9a-f]+ <.*>:$/ { fn = $2; counted = (engine == "all" || fn ~ /ggml|whisper/); if (counted) funcs++; next }
    counted && avx2($0) { hits++; if (hits <= 20) print fn " " $0 }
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
