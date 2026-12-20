#!/usr/bin/env bash
# Tests packaging/server/check-baseline.sh: with small objects from gcc (AVX2/FMA code is
# found in an object and an archive, AVX-only code passes, a stripped program is an error
# instead of a green result), with one assembled instruction per function (every kind of
# AVX2, FMA, BMI and AVX-512 instruction must be found, the AVX and F16C ones must not),
# and with the test itself: a check that always says yes or always says no must fail it.
# Needs gcc and binutils.
#
#   CHECK=PATH  the program under test (default: packaging/server/check-baseline.sh)
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
check=${CHECK:-$root/packaging/server/check-baseline.sh}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# the verdict of one run against what was expected: 0 when they agree
agrees() { # agrees ok|fail STATUS
  if [ "$1" = ok ]; then
    [ "$2" = 0 ]
  else
    [ "$2" != 0 ]
  fi
}
expect() { # expect ok|fail FILE...
  local want=$1 status=0
  shift
  "$check" "$@" >"$work/out" 2>&1 || status=$?
  if ! agrees "$want" "$status"; then
    echo "FAIL: check-baseline $* should be $want, exit status $status" >&2
    cat "$work/out" >&2
    exit 1
  fi
  echo "  $want: $* -> $(tail -1 "$work/out" | cut -c1-100)"
}

if [ -z "${NO_SELFTEST:-}" ]; then
  echo "the test itself: a check that always agrees or always objects must fail it"
  for fake in /bin/true /bin/false; do
    if NO_SELFTEST=1 CHECK=$fake "$0" >"$work/self" 2>&1; then
      echo "FAIL: this test passes with $fake as check-baseline.sh" >&2
      exit 1
    fi
    echo "  with $fake instead of the check: fails, as it must"
  done
  agrees ok 1 && { echo "FAIL: agrees ok 1" >&2; exit 1; }
  agrees fail 0 && { echo "FAIL: agrees fail 0" >&2; exit 1; }
fi

cd "$work"
echo "objects from gcc"
cat >avx2.c <<'C'
#include <immintrin.h>
void ggml_fma(float *a, const float *b, int n) { for (int i = 0; i < n; i += 8) _mm256_storeu_ps(a + i, _mm256_fmadd_ps(_mm256_loadu_ps(a + i), _mm256_loadu_ps(b + i), _mm256_loadu_ps(a + i))); }
void ggml_int(int *a, const int *b, int n) { for (int i = 0; i < n; i += 8) _mm256_storeu_si256((void *)(a + i), _mm256_add_epi32(_mm256_loadu_si256((void *)(a + i)), _mm256_loadu_si256((void *)(b + i)))); }
C
cat >avx.c <<'C'
#include <immintrin.h>
void ggml_add(float *a, const float *b, int n) { for (int i = 0; i < n; i += 8) _mm256_storeu_ps(a + i, _mm256_add_ps(_mm256_loadu_ps(a + i), _mm256_loadu_ps(b + i))); }
int main(void) { float a[8] = {0}, b[8] = {0}; ggml_add(a, b, 8); return (int)a[0]; }
C
gcc -O2 -mavx2 -mfma -c avx2.c -o avx2.o
gcc -O2 -mavx -mno-avx2 -mno-fma -c avx.c -o avx.o
ar rcs libavx2.a avx2.o
ar rcs libavx.a avx.o
gcc -O2 -mavx -mno-avx2 -mno-fma avx.c -o prog
strip -o prog-stripped prog
expect fail avx2.o
expect fail libavx2.a
expect ok avx.o
expect ok libavx.a
expect ok prog
expect fail prog-stripped
expect fail avx.o avx2.o

echo "one assembled instruction per function"
# AT&T syntax, as objdump prints it. Not found by an earlier version of the check:
# vpermpd, vpsllvd with xmm. Each line becomes a function ggml_N in its own archive.
cat >must-find.txt <<'ASM'
vpsllvd %xmm1,%xmm2,%xmm3
vpsrlvd %xmm1,%xmm2,%xmm3
vpsravd %xmm1,%xmm2,%xmm3
vpsllvq %xmm1,%xmm2,%xmm3
vpsrlvq %xmm1,%xmm2,%xmm3
vpermpd $1,%ymm1,%ymm2
vpermps %ymm1,%ymm2,%ymm3
vpermd %ymm1,%ymm2,%ymm3
vpermq $1,%ymm1,%ymm2
vperm2i128 $1,%ymm1,%ymm2,%ymm3
vpbroadcastb %xmm1,%xmm2
vpbroadcastw %xmm1,%ymm2
vpbroadcastd %xmm1,%xmm2
vpbroadcastq (%rax),%xmm1
vpgatherdd %xmm1,(%rax,%xmm2,4),%xmm3
vpgatherdq %xmm1,(%rax,%xmm2,4),%xmm3
vgatherdps %xmm1,(%rax,%xmm2,4),%xmm3
vgatherqpd %ymm1,(%rax,%ymm2,4),%ymm3
vpmaskmovd (%rax),%xmm1,%xmm2
vpmaskmovq (%rax),%ymm1,%ymm2
vinserti128 $1,%xmm1,%ymm2,%ymm3
vextracti128 $1,%ymm1,%xmm2
vpblendd $1,%xmm1,%xmm2,%xmm3
vbroadcastss %xmm1,%ymm2
vbroadcastsd %xmm1,%ymm2
vbroadcasti128 (%rax),%ymm1
vpaddd %ymm1,%ymm2,%ymm3
vpxor %ymm1,%ymm2,%ymm3
vpshufb %ymm1,%ymm2,%ymm3
vpmovmskb %ymm1,%eax
vfmadd231ps %ymm1,%ymm2,%ymm3
vfmadd132sd %xmm1,%xmm2,%xmm3
vfmsub213ps %ymm1,%ymm2,%ymm3
vfnmadd231pd %xmm1,%xmm2,%xmm3
vfnmsub213pd %xmm1,%xmm2,%xmm3
vfmaddsub132ps %ymm1,%ymm2,%ymm3
vfmsubadd231pd %ymm1,%ymm2,%ymm3
shlx %rax,%rbx,%rcx
shrx %rax,%rbx,%rcx
sarx %rax,%rbx,%rcx
rorx $3,%rax,%rbx
bzhi %rax,%rbx,%rcx
mulx %rax,%rbx,%rcx
pdep %rax,%rbx,%rcx
pext %rax,%rbx,%rcx
andn %rax,%rbx,%rcx
bextr %rax,%rbx,%rcx
blsr %rax,%rbx
blsi %rax,%rbx
blsmsk %rax,%rbx
vaddps %zmm1,%zmm2,%zmm3
vmovdqu64 (%rax),%zmm1
kmovw %k1,%eax
ASM
cat >may-find-not.txt <<'ASM'
vaddps %ymm1,%ymm2,%ymm3
vmulps (%rax),%ymm2,%ymm3
vmovups (%rax),%ymm1
vmovdqu (%rax),%ymm1
vmovdqa %ymm1,%ymm2
vpermilps $1,%xmm1,%xmm2
vpermilps $1,%ymm1,%ymm2
vpermilpd $1,%ymm1,%ymm2
vptest %ymm1,%ymm2
vptest %xmm1,%xmm2
vpaddd %xmm1,%xmm2,%xmm3
vpxor %xmm1,%xmm2,%xmm3
vpshufb %xmm1,%xmm2,%xmm3
vpmovmskb %xmm1,%eax
vbroadcastss (%rax),%ymm1
vbroadcastsd (%rax),%ymm1
vbroadcastss (%rax),%xmm1
vbroadcastf128 (%rax),%ymm1
vinsertf128 $1,%xmm1,%ymm2,%ymm3
vextractf128 $1,%ymm1,%xmm2
vperm2f128 $1,%ymm1,%ymm2,%ymm3
vcvtph2ps %xmm1,%ymm2
vcvtps2ph $0,%ymm1,%xmm2
vandps %ymm1,%ymm2,%ymm3
vxorps %ymm1,%ymm2,%ymm3
vblendvps %ymm1,%ymm2,%ymm3,%ymm4
vzeroupper
bsf %rax,%rbx
popcnt %rax,%rbx
ASM
i=0
while IFS= read -r insn; do
  i=$((i + 1))
  printf '.text\n.globl ggml_%d\nggml_%d:\n  %s\n  ret\n' "$i" "$i" "$insn" >"m$i.s"
  as --64 "m$i.s" -o "m$i.o" 2>"as.err" || { echo "FAIL: the assembler refuses '$insn'" >&2; cat as.err >&2; exit 1; }
  ar rcs "m$i.a" "m$i.o"
  status=0
  "$check" "m$i.a" >"$work/out" 2>&1 || status=$?
  agrees fail "$status" || { echo "FAIL: not found: $insn" >&2; cat "$work/out" >&2; exit 1; }
done <must-find.txt
echo "  $i instructions of AVX2, FMA, BMI and AVX-512: all found"
n=0
while IFS= read -r insn; do
  n=$((n + 1))
  printf '.text\n.globl ggml_%d\nggml_%d:\n  %s\n  ret\n' "$n" "$n" "$insn" >"o$n.s"
  as --64 "o$n.s" -o "o$n.o" 2>"as.err" || { echo "FAIL: the assembler refuses '$insn'" >&2; cat as.err >&2; exit 1; }
  ar rcs "o$n.a" "o$n.o"
  status=0
  "$check" "o$n.a" >"$work/out" 2>&1 || status=$?
  agrees ok "$status" || { echo "FAIL: wrongly found: $insn" >&2; cat "$work/out" >&2; exit 1; }
done <may-find-not.txt
echo "  $n instructions of AVX, F16C and the baseline: none reported"
echo "server-baseline: ok"
