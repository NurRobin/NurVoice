#!/usr/bin/env bash
# Writes one second of silence (16 kHz, mono, 16 bit) to FILE, with nothing but bash:
# the image of the lean server has no other tool. Run it where the file is needed:
#   docker exec -i NAME bash -s /tmp/a.wav <packaging/server/make-wav.sh
set -euo pipefail
out=${1:?usage: make-wav.sh FILE}
{
  printf 'RIFF\x24\x7d\x00\x00WAVEfmt \x10\x00\x00\x00\x01\x00\x01\x00\x80\x3e\x00\x00\x00\x7d\x00\x00\x02\x00\x10\x00data\x00\x7d\x00\x00'
  head -c 32000 /dev/zero
} >"$out"
