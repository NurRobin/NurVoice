# Long recordings test

`tests/asr-long.sh` runs only `asr-bench` and the ASR child, not the service.
The models have to be installed locally; the test is not part of `cargo test`.

```sh
cargo build --locked --release -p nurvoiced --bin asr-bench
scripts/build-asr.sh cpu
tests/asr-long.sh
```

It compares the English single sentences with two concatenations: all
sentences with 600 ms pauses, and about four minutes with varied pauses and a
changing sentence order. It fails when the WER is more than two percentage
points above the WER of the same single sentences, or when a sentence that is
recognised well on its own is almost completely missing from a concatenation.
Sentence coverage counts every occurrence, also when a sentence repeats.

`NURVOICE_VOICE_DIR` can point to an additional private German set with
`sentences.json` (list of reference texts) and `wav/s00.wav`, `wav/s01.wav`
and so on. Private recordings stay outside the repository; the script prints
no transcripts.

To compare models, pass a comma-separated model list as the argument.
`asr-bench … --models … --long` measures the same recordings without a
threshold; `--cpu` forces the processor, without it the GPU is tried.
`NURVOICE_ASR_BIN` points to a specific ASR binary, for example for a
before/after comparison. For direct measurements `NURVOICE_CONFIG` sets the
language (`en` or `de`). `--summary-only` leaves out the transcripts.
