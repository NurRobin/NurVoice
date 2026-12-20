#!/usr/bin/env bash
# Tests packaging/server/check-baseline.sh with small objects from gcc: AVX2/FMA code
# is found (object, archive), AVX-only code passes, a stripped program is an error
# instead of a green result. Needs gcc and binutils.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
check=$root/packaging/server/check-baseline.sh
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cd "$work"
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
expect() { # expect ok|fail FILE
  local want=$1 status=0
  shift
  "$check" "$@" >out 2>&1 || status=$?
  if [ "$want" = ok ] && [ "$status" != 0 ] || [ "$want" = fail ] && [ "$status" = 0 ]; then
    echo "FAIL: check-baseline $* should $want, exit $status" >&2; cat out >&2; exit 1
  fi
  echo "  $want: $* -> $(tail -1 out | cut -c1-110)"
}
expect fail avx2.o
expect fail libavx2.a
expect ok avx.o
expect ok libavx.a
expect ok prog
expect fail prog-stripped
expect fail avx.o avx2.o
echo "server-baseline: ok"
